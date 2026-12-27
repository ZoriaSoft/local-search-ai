//! The application engine: folder management, incremental indexing in a
//! background thread, live folder watching, search and document views.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use parking_lot::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use notify::RecursiveMode;
use notify_debouncer_full::{new_debouncer_opt, DebounceEventResult, Debouncer, NoCache};
use rayon::prelude::*;
use serde::Serialize;

use crate::catalog::{display_path, is_within, normalize_folder, Catalog, DuplicateGroup, FailureInfo, FileRecord, FolderInfo};
use crate::embed::{document_title, EmbedConfig, Embedder};
use crate::extract::{Extractor, MAX_IMAGE_FILE_BYTES, MAX_OFFICE_FILE_BYTES, MAX_TEXT_FILE_BYTES};
use crate::index::{
    compile_safe_regex, date_snippet, lead_snippet, page_stats, query_terms, quoted_phrases,
    set_custom_synonyms, snippets, terms_present, utf16_ranges, Matcher, SearchFilter, SearchIndex,
    SearchOptions, SearchResults,
};
use crate::llm::{LlmAnswer, LlmConfig, LlmManager, LlmSourceChunk, LlmStatus, QueryTranslation};
use crate::model::{is_low_confidence, DocMeta, ExtractedDocument, FileKind, TextSource, WordBox};
use crate::query::{FieldFilter, QueryConstraints};
use crate::ocr::{is_cancelled, Cancelled, OcrConfig};
use crate::rerank::{rerank_candidates, RerankStatus, Reranker, DEFAULT_RERANK_TOP_K};
use crate::schedule::{local_now, local_to_unix, FolderSchedule};
use crate::sync::{FolderSyncMode, SharedManifest, SyncReport};
use crate::vectors::{
    fuse, idf_coverage, is_code_query, short_text_adjusted, term_weights, FusedHit, HybridOptions, VectorIndex,
};

/// OCR pages whose mean Tesseract word confidence is below this are flagged.
/// The values were measured on a labelled 200-document Turkish corpus.
pub const LOW_CONFIDENCE_FLOOR: f32 = 0.60;
const SNIPPET_WIDTH: usize = 220;
/// Pages a `tarih:` result looks through for the date it shows.
const FIELD_SNIPPET_PAGES: i64 = 2_000;
/// A scan makes its first batch searchable after this many files...
const COMMIT_EVERY: usize = 25;
/// ...and later batches at most this often. Each index commit syncs the
/// index files to disk and reloads the searcher while every worker waits
/// for the writer; committing every 25 files made a large folder spend
/// most of its time committing (about 13 files/s with the CPU idle).
const COMMIT_GAP: Duration = Duration::from_secs(5);
/// Rendered preview pages kept in memory (each a JPEG of ~100–400 KB).
const PAGE_IMAGE_CACHE: usize = 24;
pub const PAGE_IMAGE_MIN_WIDTH: u32 = 200;
pub const PAGE_IMAGE_MAX_WIDTH: u32 = 2400;

/// Page text read into memory for the search path: the first
/// `SNIPPET_READ_BYTES` bytes (incremental blob read) plus whether the
/// stored page continues beyond them.
struct PageRead {
    text: String,
    truncated: bool,
}
/// How much of a stored page the search path may read before a match is
/// decided from the head + anchor-located tail instead of a full decode.
const SNIPPET_READ_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum IndexPhase {
    Idle,
    Scanning,
    Indexing,
    /// Writing chunk embeddings for files whose extraction finished
    /// (upgrade backfill or an embed that was skipped mid-scan).
    Embedding,
    Committing,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexProgress {
    pub phase: IndexPhase,
    pub total: usize,
    pub done: usize,
    pub failed: usize,
    pub current: Option<String>,
    /// Chunks of the file being embedded (`current`), in the backfill and
    /// during a scan's embeds; done/total remain file counts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunks_done: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunks_total: Option<usize>,
    /// Heartbeat while tokenizing or waiting inside a long ONNX run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding_elapsed_secs: Option<u64>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub watching: bool,
    /// A cancel was requested and the run is winding down (running OCR is
    /// being stopped).
    pub cancelling: bool,
    /// The last run was cancelled before it finished; what it indexed is
    /// kept and a rescan resumes with the rest.
    pub cancelled: bool,
    /// Second stage, shown next to "text read" (`done/total`): files of this
    /// run whose semantic (embedding) index is finished, out of the files
    /// that need one (readable text, a working model). During a scan the
    /// total grows as text is read; in the backfill it is the pending list.
    /// Both stay 0 without a model.
    pub embed_done: usize,
    pub embed_total: usize,
    /// First stage: files whose text is read (or failed to read) in this
    /// run, counted before their embed starts — `done` waits for the embed.
    pub text_done: usize,
    /// Files a cancelled scan never read (0 otherwise).
    pub unread: usize,
    /// While the folders are listed (`Scanning`): supported files found so
    /// far, and how many of them are new or changed and will be read.
    pub found: usize,
    pub queued: usize,
    /// Set while idle: catalogued files whose text is read but whose
    /// semantic index is pending (embedded=0). `None` without a model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_embed: Option<usize>,
}

impl IndexProgress {
    /// A fresh run starting in `phase`.
    fn start(phase: IndexPhase, watching: bool) -> Self {
        IndexProgress {
            phase,
            total: 0,
            done: 0,
            failed: 0,
            current: None,
            chunks_done: None,
            chunks_total: None,
            embedding_elapsed_secs: None,
            started_at: Some(now()),
            finished_at: None,
            watching,
            cancelling: false,
            cancelled: false,
            embed_done: 0,
            embed_total: 0,
            text_done: 0,
            unread: 0,
            found: 0,
            queued: 0,
            pending_embed: None,
        }
    }

    fn clear_embedding(&mut self) {
        self.chunks_done = None;
        self.chunks_total = None;
        self.embedding_elapsed_secs = None;
    }

}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snippet {
    pub page: Option<usize>,
    pub text: String,
    pub highlights: Vec<(usize, usize)>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub path: String,
    pub file_name: String,
    pub folder: String,
    pub kind: FileKind,
    pub size: i64,
    pub modified: i64,
    pub page_count: i64,
    pub low_confidence_pages: i64,
    pub ocr_pages: i64,
    /// Pages that could not be read (render/OCR failure); not searchable.
    pub failed_pages: i64,
    /// In the results only because the vector index ranked it (RRF fusion);
    /// the BM25 side found nothing — the "anlamca benzer" badge.
    pub semantic_only: bool,
    /// Found only by its file name (no page text matched).
    pub name_only: bool,
    /// Total matched occurrences across scanned pages of this file (0 when
    /// semantic-only, name-only or beyond export excerpt cap).
    pub hit_count: usize,
    /// Number of pages containing at least one match.
    pub matched_pages: usize,
    pub score: f32,
    pub snippets: Vec<Snippet>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    pub total: usize,
    pub hits: Vec<SearchHit>,
    pub took_ms: u64,
}

/// Wall time of one search per stage, in ms (latency work).
/// `catalog_wait` is the time spent waiting for the catalog lock and is
/// also part of the stage it happened in.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchTiming {
    /// Query embedding (tokenizer + the query session).
    pub embed: f64,
    /// Tantivy (BM25 candidates and total).
    pub bm25: f64,
    /// Head coverage: per-term file counts and page-prefix reads.
    pub coverage: f64,
    /// Per-term unfiltered file counts, also broken down in `coverage_terms`.
    pub coverage_counts: f64,
    /// Catalog document-count and page-prefix reads (excluding lock waits).
    pub coverage_reads: f64,
    /// Matching the page prefixes against the query terms.
    pub coverage_match: f64,
    pub coverage_terms: Vec<(String, f64)>,
    /// Page-prefix read attempts and bytes returned by successful reads.
    pub coverage_page_reads: usize,
    pub coverage_bytes: usize,
    /// Vector scan (part of `fusion`).
    pub vectors: f64,
    /// Vector candidates fused with BM25 (includes `vectors`).
    pub fusion: f64,
    /// Snippet page reads and matching.
    pub snippets: f64,
    pub catalog_wait: f64,
    pub total: f64,
}

/// Order of the results. `Relevance` is the ranked order; the others sort
/// the complete result set (ties keep the relevance order).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SearchSort {
    #[default]
    Relevance,
    Newest,
    Oldest,
    NameAsc,
    NameDesc,
    Largest,
    Smallest,
    Folder,
}

impl SearchSort {
    pub fn parse(value: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(value.to_string())).ok()
    }
}

/// Most rows one export writes (Excel's sheet holds 1,048,576).
pub const EXPORT_MAX_ROWS: usize = 1_000_000;
/// Rows of an export that get an excerpt; reading page text for every one
/// of 100,000 results would make the export take minutes.
pub const EXPORT_EXCERPT_ROWS: usize = 2_000;

#[derive(Clone, Debug)]
pub struct SearchRequest {
    pub query: String,
    pub kinds: Vec<FileKind>,
    pub modified_after: Option<i64>,
    pub modified_before: Option<i64>,
    /// File size bounds in bytes (inclusive); `None` = unbounded.
    pub min_size: Option<i64>,
    pub max_size: Option<i64>,
    /// Optional registered folder ID to scope search to a single folder.
    pub folder_id: Option<i64>,
    pub sort: SearchSort,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageView {
    pub index: usize,
    pub text: String,
    pub source: TextSource,
    pub confidence: Option<f32>,
    pub low_confidence: bool,
    pub highlights: Vec<(usize, usize)>,
    /// Why this page could not be read; `None` for readable pages.
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentView {
    pub path: String,
    pub file_name: String,
    pub kind: FileKind,
    pub size: i64,
    pub modified: i64,
    pub pages: Vec<PageView>,
}

/// A rendered page for the preview's "Sayfa" tab.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageImage {
    pub page: usize,
    pub width: u32,
    pub height: u32,
    /// `data:image/jpeg;base64,…` (allowed by the CSP's `img-src data:`).
    pub data_url: String,
}

type PageImageKey = (String, usize, u32, i64, Option<u32>);
type PageWordsKey = (String, usize, i64, Option<u32>);

/// Where a query's matches sit on a scanned page: word boxes as fractions
/// of the page, in reading order, for marking them on the "Sayfa" image.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageMatches {
    pub page: usize,
    pub boxes: Vec<WordBox>,
}

/// Scanned pages whose OCR words are kept in memory for match boxes.
const PAGE_WORDS_CACHE: usize = 16;

/// The words that the matcher marks, looking at the words joined the way
/// OCR text is (so stems, phrases and Turkish folding work as in the text).
fn matched_boxes(words: &[WordBox], matcher: &Matcher) -> Vec<WordBox> {
    let mut text = String::new();
    let mut spans = Vec::with_capacity(words.len());
    for word in words {
        if !text.is_empty() {
            text.push(' ');
        }
        let start = text.len();
        text.push_str(&word.text);
        spans.push((start, text.len()));
    }
    let ranges = matcher.page_ranges(&text);
    words
        .iter()
        .zip(spans)
        .filter(|(_, (start, end))| ranges.iter().any(|&(from, to)| from < *end && *start < to))
        .map(|(word, _)| word.clone())
        .collect()
}

/// Typed failure codes matching docs/API.md `ErrorCode`.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("{code}: {message}")]
    Coded { code: &'static str, message: String },
}

impl EngineError {
    pub fn code(&self) -> &'static str {
        match self {
            EngineError::Coded { code, .. } => code,
        }
    }
    pub fn new(code: &'static str, message: impl Into<String>) -> anyhow::Error {
        EngineError::Coded { code, message: message.into() }.into()
    }
}

/// Document languages a user can pick for scanned pages, as Tesseract
/// language codes. `tur+eng` reads mixed archives at about 1.6× the OCR time
/// of a single language. On noisy synthetic scans Turkish-only OCR misread
/// 44% of an English page and `tur+eng` 20%, with Turkish pages at 6-7%.
pub const OCR_LANGUAGES: &[&str] = &["tur", "eng", "tur+eng"];
/// Catalog setting holding the chosen document language.
const OCR_LANGUAGE_SETTING: &str = "ocr_language";
/// Catalog setting holding an optional intranet folder for offline updates.
const INTRANET_UPDATE_DIR_SETTING: &str = "intranet_update_dir";
/// Catalog setting holding user/institution synonym lines (`a = b, c`).
const CUSTOM_SYNONYMS_SETTING: &str = "custom_synonyms";
/// Catalog setting toggling OCR on embedded images inside DOCX/PPTX (`"1"` / `"0"`).
const OFFICE_IMAGE_OCR_SETTING: &str = "office_image_ocr";
/// Optional local/intranet folder containing an ONNX cross-encoder reranker.
const RERANKER_DIR_SETTING: &str = "reranker_dir";
/// `"1"` enables optional cross-encoder reranking when a model folder is configured.
const RERANKER_ENABLED_SETTING: &str = "reranker_enabled";
/// Optional local `llama-server` executable path for offline 1.5B–2B GGUF AI.
const LLM_SERVER_PATH_SETTING: &str = "llm_server_path";
/// Optional local or intranet `.gguf` model path.
const LLM_MODEL_PATH_SETTING: &str = "llm_model_path";
/// How often the scheduler polls subscriber folders' `manifest.json` (~1 KB).
const SYNC_POLL_SECS: i64 = 15 * 60;

/// The document-language setting as the UI shows it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrLanguageInfo {
    /// Current Tesseract language code (`tur`, `eng`, `tur+eng`).
    pub language: String,
    /// The choices whose models are installed, in `OCR_LANGUAGES` order.
    pub available: Vec<String>,
    /// Indexed scans read with another language, still to be read again.
    pub pending_rereads: i64,
}

pub struct EnginePaths {
    pub data_dir: PathBuf,
    pub pdfium_dir: PathBuf,
    pub ocr: OcrConfig,
    /// Concurrent Tesseract processes across all files and pages;
    /// 0 = `max(1, cores - 1)`.
    pub ocr_jobs: usize,
    /// Level skewed scans before OCR (see `deskew.rs`);
    /// the app turns it on.
    pub deskew: bool,
    /// Semantic embedding pieces (ONNX runtime + model + tokenizer). `None`
    /// disables semantic ranking entirely (no model bundled, e.g. tests).
    pub embed: Option<EmbedConfig>,
}

enum Job {
    Folder(i64),
    All,
    /// Every folder without a schedule (start-up, resume after a removal):
    /// timed folders are scanned only in their window or on request.
    Live,
    Paths(Vec<PathBuf>),
    /// Drop a folder's records whose kind is no longer selected. Quick (no
    /// extraction) and never discarded by a cancel.
    Purge(i64),
    /// Run the embedding backfill now ("Şimdi tamamla" after a cancel).
    Embed,
    /// Scan folders just added from an index pack (reads only what changed
    /// since the pack was made, after rebuilding the search index). Like
    /// `Purge`, never discarded by a cancel: the import itself cancels the
    /// run in progress to get the scan lock.
    Imported(Vec<i64>),
    /// Scan every folder again after a removal stopped a run. Like `Purge`,
    /// never discarded by the cancel that removal caused.
    Resume,
    /// Pull new deltas from `.zoria-index/manifest.json` for one subscriber folder.
    Sync(i64),
    /// Pull new deltas for every subscriber folder.
    SyncAll,
    /// Publish base/delta pack for one publisher folder.
    Publish(i64),
    /// Tests: answered once every job queued before it has run (or dropped
    /// by a cancel, which drops the sender).
    #[cfg(test)]
    Barrier(Sender<()>),
}

pub type ProgressSink = Arc<dyn Fn(&IndexProgress) + Send + Sync>;
/// Optional extra observer used by the blocking evaluation path.
type Observer<'a> = Option<&'a (dyn Fn(&IndexProgress) + Sync)>;
pub type ChangedSink = Arc<dyn Fn(i64) + Send + Sync>;

pub struct Engine {
    catalog: Arc<Mutex<Catalog>>,
    index: Arc<SearchIndex>,
    extractor: Arc<Extractor>,
    embedder: Option<Arc<Embedder>>,
    vectors: Arc<VectorIndex>,
    reranker: Arc<Reranker>,
    llm: Arc<LlmManager>,
    hybrid: parking_lot::RwLock<HybridOptions>,
    progress: Arc<Mutex<IndexProgress>>,
    jobs: Sender<Job>,
    cancel: Arc<AtomicBool>,
    on_progress: ProgressSink,
    on_changed: ChangedSink,
    // No file-id cache: on Windows it opens every file under every folder each
    // time a folder is watched (seconds to minutes on a large tree), and the
    // worker classifies each changed path itself, renames included.
    watcher: Mutex<Option<Debouncer<notify::RecommendedWatcher, NoCache>>>,
    /// Serializes every catalog/index mutation a scan performs: the worker's
    /// queued jobs, `index_folder_blocking`, `remove_folder` and the
    /// embedding backfill. Without it a synchronous caller could scan a
    /// folder while the worker's own scan of it was in flight (same files
    /// extracted twice, torn stores) and a folder removal could resurrect
    /// its records through an in-flight store.
    scan: Arc<Mutex<()>>,
    index_dir: PathBuf,
    /// `catalog.db`, read through its own connection by pack exports.
    catalog_path: PathBuf,
    /// Local scratch directory (OCR renders, index packs in transit).
    scratch_dir: PathBuf,
    ready: Arc<Ready>,
    page_images: Mutex<lru::LruCache<PageImageKey, Arc<PageImage>>>,
    page_words: Mutex<lru::LruCache<PageWordsKey, Arc<Vec<WordBox>>>>,
    /// The timed run the scheduler started, until it ends or its window closes.
    timed: Mutex<Option<TimedRun>>,
    /// Unix time subscriber folders were last polled by the scheduler.
    last_sync_poll: Mutex<i64>,
}

/// How often the scheduler looks at the clock.
const SCHEDULE_TICK: Duration = Duration::from_secs(20);

struct TimedRun {
    ends_at: i64,
    /// The run was seen in progress, so idle afterwards means it finished.
    seen_running: bool,
}

/// Set once the start-up work (index rebuild, if any, and the initial rescan)
/// has finished.
#[derive(Default)]
struct Ready {
    done: Mutex<bool>,
    signal: Condvar,
}

impl Ready {
    fn set(&self) {
        *self.done.lock() = true;
        self.signal.notify_all();
    }
}

/// Counts total matched spans and distinct matched pages for a search hit
/// (bounded to the first 64 pages so huge PDFs stay fast on the result list).
fn count_doc_matches(catalog: &Catalog, path: &str, page_count: i64, matcher: &Matcher) -> (usize, usize) {
    const MAX_COUNT_PAGES: usize = 64;
    let pages = page_count.clamp(0, MAX_COUNT_PAGES as i64) as usize;
    let mut hits = 0usize;
    let mut matched_pages = 0usize;
    for index in 0..pages {
        if let Ok(Some((text, _))) = catalog.page_text_prefix(path, index, SNIPPET_READ_BYTES) {
            let count = matcher.page_ranges(&text).len();
            if count > 0 {
                hits += count;
                matched_pages += 1;
            }
        }
    }
    (hits, matched_pages)
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn file_times(meta: &std::fs::Metadata) -> Result<(i64, i64, u32)> {
    let modified = meta.modified()?.duration_since(UNIX_EPOCH)?;
    Ok((meta.len() as i64, modified.as_secs() as i64, modified.subsec_nanos()))
}

fn path_key(path: &Path) -> String {
    display_path(path)
}

/// A link that redirects traversal: a symlink, or on Windows a junction or
/// any other name-surrogate reparse point — exactly what
/// `FileType::is_symlink` reports there. Every other reparse point is an
/// ordinary file or folder: OneDrive/SharePoint "Files On-Demand"
/// placeholders and deduplicated files on a file server carry one too, and
/// treating the plain reparse attribute as a link silently skipped whole
/// synced trees. Full scans and watcher updates share this policy.
fn is_link(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn is_absent(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
}

/// The explicitly registered root may itself be a link. No child, nor any
/// ancestor between a child and that root, may redirect traversal. Inspect
/// ancestors even for vanished paths; a watcher can deliver a leaf below a
/// junction without ever delivering an event for the junction itself.
fn allowed_child_path(root: &Path, path: &Path) -> std::io::Result<bool> {
    allowed_child_path_cached(root, path, None)
}

/// `allowed_child_path` for many files of one run: a folder between a file
/// and its root that was already checked in this run is not asked again.
/// Without it every file cost one request per folder level — on a network
/// share, tens of round trips per file before a byte was read.
fn allowed_child_path_cached(root: &Path, path: &Path, checked: Option<&Mutex<HashSet<PathBuf>>>) -> std::io::Result<bool> {
    if path.components().any(|part| {
        matches!(part, std::path::Component::ParentDir)
            || matches!(part, std::path::Component::Normal(name) if name.eq_ignore_ascii_case(crate::sync::SHARED_INDEX_DIR))
    }) {
        return Ok(false);
    }
    let root_key = normalize_folder(&path_key(root));
    let key = normalize_folder(&path_key(path));
    if key == root_key {
        return Ok(true);
    }
    if !is_within(&key, &root_key) {
        return Ok(false);
    }
    let mut children = Vec::new();
    let mut within_root = false;
    for ancestor in path.ancestors() {
        if normalize_folder(&path_key(ancestor)) == root_key {
            within_root = true;
            break;
        }
        children.push(ancestor);
    }
    if !within_root {
        return Ok(false);
    }
    for child in children.into_iter().rev() {
        let folder = child != path;
        if folder && checked.is_some_and(|checked| checked.lock().contains(child)) {
            continue;
        }
        match std::fs::symlink_metadata(child) {
            Ok(meta) if is_link(&meta) => return Ok(false),
            Ok(meta) => {
                if let Some(checked) = checked.filter(|_| folder && meta.is_dir()) {
                    checked.lock().insert(child.to_path_buf());
                }
            }
            Err(error) if is_absent(&error) => {},
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

impl Engine {
    pub fn open(paths: EnginePaths, on_progress: ProgressSink, on_changed: ChangedSink) -> Result<Arc<Self>> {
        let index_dir = paths.data_dir.join("index");
        let catalog_path = paths.data_dir.join("catalog.db");
        let scratch_dir = paths.data_dir.join("scratch");
        let catalog = Arc::new(Mutex::new(Catalog::open(&catalog_path)?));
        let missing_index = !index_dir.join("meta.json").is_file();
        let index = Arc::new(SearchIndex::open(&index_dir)?);
        // A nonempty index can still have missed the last SQLite batch.
        // Clean startups do not rebuild (including archives of blank files).
        let rebuild = missing_index || index.discarded_stale() || catalog.lock().index_dirty()?;
        // The user's document language, unless its models went missing.
        let mut ocr = paths.ocr;
        if let Some(language) = catalog.lock().setting(OCR_LANGUAGE_SETTING)? {
            let candidate = OcrConfig { language, ..ocr.clone() };
            if OCR_LANGUAGES.contains(&candidate.language.as_str()) && candidate.missing_models().is_empty() {
                ocr = candidate;
            }
        }
        let extractor = Arc::new(Extractor::new(
            &paths.pdfium_dir,
            ocr,
            scratch_dir.clone(),
            paths.ocr_jobs,
        )
        .with_deskew(paths.deskew));
        if let Some(flag) = catalog.lock().setting(OFFICE_IMAGE_OCR_SETTING)? {
            extractor.set_office_image_ocr(flag != "0" && !flag.eq_ignore_ascii_case("false"));
        }
        let progress = Arc::new(Mutex::new(IndexProgress {
            started_at: None,
            ..IndexProgress::start(IndexPhase::Idle, false)
        }));
        let (jobs, receiver) = channel();
        let embedder = paths.embed.as_ref().map(|config| Arc::new(Embedder::new(config.clone())));
        let ort_runtime = paths
            .embed
            .as_ref()
            .map(|c| c.runtime.clone())
            .unwrap_or_default();
        let (reranker, llm) = {
            let cat = catalog.lock();
            let rerank_dir = cat
                .setting(RERANKER_DIR_SETTING)?
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from);
            let rerank_enabled = cat
                .setting(RERANKER_ENABLED_SETTING)?
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            let server_path = cat
                .setting(LLM_SERVER_PATH_SETTING)?
                .filter(|v| !v.trim().is_empty());
            let model_path = cat
                .setting(LLM_MODEL_PATH_SETTING)?
                .filter(|v| !v.trim().is_empty());
            (
                Arc::new(Reranker::new(ort_runtime, rerank_dir, rerank_enabled)),
                Arc::new(LlmManager::new(LlmConfig { server_path, model_path })),
            )
        };
        // The vector index mirrors the catalog's stored chunks; the worker
        // keeps it in step on every store/forget.
        let vectors = Arc::new(VectorIndex::empty());
        if embedder.is_some() {
            let catalog = catalog.lock();
            let mut by_path: HashMap<String, (FileKind, i64, Vec<(usize, Vec<f32>)>)> = HashMap::new();
            for (path, kind, modified, page, vector) in catalog.all_chunks()? {
                by_path.entry(path).or_insert((kind, modified, Vec::new())).2.push((page, vector));
            }
            for (path, (kind, modified, chunks)) in by_path {
                vectors.set(&path, kind, modified, &chunks);
            }
        }
        let engine = Arc::new(Self {
            catalog,
            index,
            extractor,
            embedder,
            vectors,
            reranker,
            llm,
            hybrid: parking_lot::RwLock::new(HybridOptions::default()),
            progress,
            jobs,
            cancel: Arc::new(AtomicBool::new(false)),
            on_progress: on_progress.clone(),
            on_changed: on_changed.clone(),
            watcher: Mutex::new(None),
            scan: Arc::new(Mutex::new(())),
            index_dir,
            catalog_path,
            scratch_dir,
            ready: Arc::new(Ready::default()),
            page_images: Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(PAGE_IMAGE_CACHE).expect("non-zero cache"),
            )),
            page_words: Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(PAGE_WORDS_CACHE).expect("non-zero cache"),
            )),
            timed: Mutex::new(None),
            last_sync_poll: Mutex::new(0),
        });
        let worker = Worker {
            catalog: engine.catalog.clone(),
            index: engine.index.clone(),
            extractor: engine.extractor.clone(),
            embedder: engine.embedder.clone(),
            vectors: engine.vectors.clone(),
            progress: engine.progress.clone(),
            scan: engine.scan.clone(),
            cancel: engine.cancel.clone(),
            catalog_path: engine.catalog_path.clone(),
            scratch_dir: engine.scratch_dir.clone(),
            on_progress,
            on_changed,
            embedding_changed: AtomicBool::new(false),
        };
        let ready = engine.ready.clone();
        let _ = engine.reload_synonyms();
        std::thread::Builder::new()
            .name("arsiv-indexer".into())
            .spawn(move || worker.run(receiver, rebuild, &ready))?;
        engine.restart_watcher()?;
        Ok(engine)
    }

    /// Starts the clock that runs timed folder updates (the app calls this
    /// once after `open`; headless callers and tests scan on demand). The
    /// thread ends after the engine is dropped.
    pub fn start_scheduler(self: &Arc<Self>) -> Result<()> {
        let scheduler = Arc::downgrade(self);
        std::thread::Builder::new().name("arsiv-schedule".into()).spawn(move || loop {
            std::thread::sleep(SCHEDULE_TICK);
            let Some(engine) = scheduler.upgrade() else { break };
            let _ = engine.schedule_tick(local_now(), now());
        })?;
        Ok(())
    }

    /// One look at the clock: stops the timed run whose window closed, or
    /// starts the scan of one timed folder whose window is open and has not
    /// run yet in this window. `local` is wall-clock time, `now` Unix seconds.
    pub(crate) fn schedule_tick(&self, local: chrono::NaiveDateTime, now: i64) -> Result<()> {
        let idle = self.progress.lock().phase == IndexPhase::Idle;
        {
            let mut timed = self.timed.lock();
            if let Some(run) = timed.as_mut() {
                if !idle {
                    run.seen_running = true;
                }
                let closed = now >= run.ends_at;
                if closed && !idle {
                    *timed = None;
                    drop(timed);
                    self.cancel_indexing();
                    return Ok(());
                }
                if !(closed || run.seen_running && idle) {
                    return Ok(());
                }
                *timed = None;
            }
        }
        let schedules = self.catalog.lock().folder_schedules()?;
        for (id, schedule, last) in schedules {
            let Some((start, end)) = schedule.window_at(local) else { continue };
            if last >= local_to_unix(start) {
                continue;
            }
            self.catalog.lock().set_schedule_last(id, now)?;
            *self.timed.lock() = Some(TimedRun { ends_at: local_to_unix(end), seen_running: false });
            self.jobs.send(Job::Folder(id)).map_err(|_| anyhow!("indexer stopped"))?;
            return Ok(());
        }
        // Poll read-only subscriber folders for new `.zoria-index/manifest.json`
        // revisions on a calm interval when idle.
        if idle {
            let mut last_poll = self.last_sync_poll.lock();
            if now.saturating_sub(*last_poll) >= SYNC_POLL_SECS {
                *last_poll = now;
                drop(last_poll);
                if !self.catalog.lock().subscriber_folder_ids()?.is_empty() {
                    let _ = self.jobs.send(Job::SyncAll);
                }
            }
        }
        Ok(())
    }

    /// Timed updates for a folder (`None`: back to live watching, and a scan
    /// now picks up what changed meanwhile). A timed folder is not watched.
    pub fn set_folder_schedule(&self, id: i64, schedule: Option<FolderSchedule>) -> Result<FolderInfo> {
        let schedule = match schedule {
            Some(schedule) => {
                let schedule = schedule.normalized();
                schedule.validate().map_err(|message| EngineError::new("schedule_invalid", message))?;
                Some(schedule)
            }
            None => None,
        };
        if !self.catalog.lock().set_folder_schedule(id, schedule.as_ref())? {
            return Err(EngineError::new("folder_missing", format!("No folder with id {id}")));
        }
        self.restart_watcher()?;
        if schedule.is_none() {
            self.jobs.send(Job::Folder(id)).map_err(|_| anyhow!("indexer stopped"))?;
        }
        self.folders()?
            .into_iter()
            .find(|f| f.id == id)
            .ok_or_else(|| anyhow!("folder vanished"))
    }

    pub fn ocr_status(&self) -> Result<String, String> {
        self.extractor.ocr_status()
    }
    pub fn pdf_status(&self) -> Result<(), String> {
        self.extractor.pdf_status()
    }
    pub fn index_dir(&self) -> &Path {
        &self.index_dir
    }

    /// Blocks until start-up indexing (catalog rebuild + initial rescan) is
    /// done. Headless callers use it so results reflect the whole index.
    pub fn wait_ready(&self) {
        let mut done = self.ready.done.lock();
        while !*done {
            self.ready.signal.wait(&mut done);
        }
    }

    /// Enables/disables inflection expansion for the search index (eval A/B).
    pub fn set_search_expansion(&self, enabled: bool) {
        self.index.set_expansion(enabled);
    }

    pub fn search_options(&self) -> SearchOptions {
        self.index.options()
    }

    /// Query-time matching switches (eval A/B); defaults are production.
    pub fn set_search_options(&self, options: SearchOptions) {
        self.index.set_options(options);
    }

    pub fn document_count(&self) -> Result<i64> {
        self.catalog.lock().document_count()
    }

    pub fn ocr_language(&self) -> Result<OcrLanguageInfo> {
        let language = self.extractor.ocr_language();
        let available = OCR_LANGUAGES
            .iter()
            .filter(|l| self.extractor.missing_models(l).is_empty())
            .map(|l| l.to_string())
            .collect();
        let pending_rereads = self.catalog.lock().files_to_reread(&language)?;
        Ok(OcrLanguageInfo { language, available, pending_rereads })
    }

    /// Sets the document language for scanned pages and saves it. Scans
    /// already read with another language are read again in the background
    /// (their current text stays searchable until then).
    pub fn set_ocr_language(&self, language: &str) -> Result<OcrLanguageInfo> {
        if !OCR_LANGUAGES.contains(&language) || !self.extractor.missing_models(language).is_empty() {
            return Err(EngineError::new("ocr_language_unavailable", language));
        }
        self.catalog.lock().set_setting(OCR_LANGUAGE_SETTING, language)?;
        let changed = self.extractor.ocr_language() != language;
        self.extractor.set_ocr_language(language);
        let info = self.ocr_language()?;
        if changed && info.pending_rereads > 0 {
            self.jobs.send(Job::All).map_err(|_| anyhow!("indexer stopped"))?;
        }
        Ok(info)
    }

    pub fn folders(&self) -> Result<Vec<FolderInfo>> {
        let mut folders = self.catalog.lock().folders()?;
        let semantic = self.embedder.as_ref().is_some_and(|e| !e.failed());
        for folder in &mut folders {
            folder.missing = !Path::new(&folder.path).is_dir();
            if !semantic {
                // Nothing will ever embed them: not "pending".
                folder.pending_embed_count = 0;
            }
        }
        Ok(folders)
    }

    /// Adds a folder indexing only `kinds` (every kind when `None`).
    pub fn add_folder(&self, path: &str, kinds: Option<&[FileKind]>) -> Result<FolderInfo> {
        let id = self.register_folder(path, kinds.unwrap_or(&FileKind::DEFAULT))?;
        let registered = self.catalog.lock().folder_path(id)?.ok_or_else(|| anyhow!("folder vanished"))?;
        self.watch_folder(&registered)?;
        self.jobs.send(Job::Folder(id)).map_err(|_| anyhow!("indexer stopped"))?;
        self.folder_info(id)
    }

    fn folder_info(&self, id: i64) -> Result<FolderInfo> {
        self.folders()?
            .into_iter()
            .find(|f| f.id == id)
            .ok_or_else(|| anyhow!("folder vanished"))
    }

    /// Catalog row for a new folder, with the API's error codes.
    fn register_folder(&self, path: &str, kinds: &[FileKind]) -> Result<i64> {
        if !Path::new(path).is_dir() {
            return Err(EngineError::new("folder_missing", format!("Not a folder: {path}")));
        }
        self.catalog.lock().add_folder_with_kinds(path, kinds).map_err(|e| match e.to_string().as_str() {
            "folder_duplicate" => EngineError::new("folder_duplicate", path),
            "folder_nested" => EngineError::new("folder_nested", path),
            "kinds_empty" => EngineError::new("kinds_empty", "Select at least one file kind"),
            _ => e,
        })
    }

    /// Adds a folder starting from an index pack (`pack.rs`) made on any
    /// computer for the same folder: its text, OCR and vectors are taken
    /// over, and the scan that follows reads only files that changed since.
    /// `pack` may sit on a network share; it is copied locally first.
    pub fn add_folder_from_pack(&self, path: &str, kinds: Option<&[FileKind]>, pack: &Path) -> Result<FolderInfo> {
        if !Path::new(path).is_dir() {
            return Err(EngineError::new("folder_missing", format!("Not a folder: {path}")));
        }
        crate::pack::read_pack_info(pack)?;
        let local = crate::pack::LocalPack::copy(pack, &self.scratch_dir)?;
        let keep_vectors = local.meta("vector_id")?.as_deref() == Some(crate::embed::VECTOR_ID);
        let kinds = kinds.unwrap_or(&FileKind::DEFAULT).to_vec();
        // The import changes the catalog like a scan does, so it takes the
        // scan lock; a run in progress (maybe hours of OCR elsewhere) is
        // cancelled first and resumed afterwards, as `remove_folder` does.
        let resume = !self.progress.lock().cancelling && self.cancel_indexing();
        let imported = {
            let _scan = self.scan.lock();
            self.register_folder(path, &kinds).and_then(|id| {
                let result = self.catalog.lock().import_pack(id, local.path(), &kinds, keep_vectors);
                match result {
                    Ok(_) => {
                        if self.embedder.is_some() {
                            self.load_folder_vectors(id)?;
                        }
                        Ok(id)
                    }
                    Err(error) => {
                        let _ = self.catalog.lock().remove_folder(id);
                        Err(error)
                    }
                }
            })
        };
        drop(local);
        if resume {
            let _ = self.jobs.send(Job::Resume);
        }
        let id = imported?;
        let registered = self.catalog.lock().folder_path(id)?.ok_or_else(|| anyhow!("folder vanished"))?;
        self.watch_folder(&registered)?;
        self.jobs.send(Job::Imported(vec![id])).map_err(|_| anyhow!("indexer stopped"))?;
        self.folder_info(id)
    }

    fn load_folder_vectors(&self, folder_id: i64) -> Result<()> {
        let chunks = self.catalog.lock().folder_chunks(folder_id)?;
        let mut by_path: HashMap<String, (FileKind, i64, Vec<(usize, Vec<f32>)>)> = HashMap::new();
        for (path, kind, modified, page, vector) in chunks {
            by_path.entry(path).or_insert((kind, modified, Vec::new())).2.push((page, vector));
        }
        for (path, (kind, modified, chunks)) in by_path {
            self.vectors.set(&path, kind, modified, &chunks);
        }
        Ok(())
    }

    /// Writes the index pack of one folder to `dest` (any folder, a network
    /// share included). Reads a consistent snapshot of the catalog while
    /// indexing and search go on; files not read yet are simply not in it.
    pub fn export_folder_pack(&self, id: i64, dest: &Path, app_version: &str) -> Result<crate::pack::PackInfo> {
        let (root, kinds) = {
            let catalog = self.catalog.lock();
            let root = catalog
                .folder_path(id)?
                .ok_or_else(|| EngineError::new("folder_missing", format!("No folder with id {id}")))?;
            (root, catalog.folder_kinds(id)?.unwrap_or_default())
        };
        let ocr_language = self.extractor.ocr_language();
        let meta = crate::pack::PackMeta {
            app_version,
            ocr_language: &ocr_language,
            vector_id: crate::embed::VECTOR_ID,
            extract_version: crate::catalog::EXTRACT_VERSION,
        };
        crate::pack::write_pack(&self.catalog_path, &self.scratch_dir, id, &root, &kinds, &meta, dest)
    }

    /// What a pack holds, for the UI to show before it is used.
    pub fn pack_info(&self, pack: &Path) -> Result<crate::pack::PackInfo> {
        crate::pack::read_pack_info(pack)
    }

    /// A pack saved inside `folder` under its standard name, if any.
    pub fn find_folder_pack(&self, folder: &Path) -> Option<crate::pack::PackInfo> {
        crate::pack::find_in_folder(folder)
    }

    /// Reads `<folder>/.zoria-index/manifest.json` if this folder has a
    /// published intranet delta index.
    pub fn find_shared_manifest(&self, folder: &Path) -> Result<Option<SharedManifest>> {
        crate::sync::read_manifest(folder)
    }

    /// Adds a shared folder in read-only Subscriber mode: never scans or OCRs
    /// the share; pulls the base/delta index from `.zoria-index/manifest.json`.
    pub fn add_folder_subscriber(&self, path: &str, kinds: Option<&[FileKind]>, check_acl: bool) -> Result<FolderInfo> {
        if !Path::new(path).is_dir() {
            return Err(EngineError::new("folder_missing", format!("Not a folder: {path}")));
        }
        if crate::sync::read_manifest(Path::new(path))?.is_none() {
            return Err(EngineError::new("pack_invalid", format!("No .zoria-index manifest in {path}")));
        }
        let kinds = kinds.unwrap_or(&FileKind::DEFAULT);
        let id = self.register_folder(path, kinds)?;
        self.catalog.lock().set_folder_sync(id, FolderSyncMode::Subscriber, check_acl)?;
        self.jobs.send(Job::Sync(id)).map_err(|_| anyhow!("indexer stopped"))?;
        self.folder_info(id)
    }

    /// Switches a folder's intranet sharing role (`local`, `publisher` or
    /// `subscriber`) and optional ACL visibility filter.
    pub fn set_folder_sync(&self, id: i64, mode: FolderSyncMode, check_acl: bool) -> Result<FolderInfo> {
        let root = self
            .catalog
            .lock()
            .folder_path(id)?
            .ok_or_else(|| EngineError::new("folder_missing", format!("No folder with id {id}")))?;
        if mode == FolderSyncMode::Subscriber && crate::sync::read_manifest(Path::new(&root))?.is_none() {
            return Err(EngineError::new("pack_invalid", format!("No .zoria-index manifest in {root}")));
        }
        self.catalog.lock().set_folder_sync(id, mode, check_acl)?;
        self.restart_watcher()?;
        match mode {
            FolderSyncMode::Subscriber => {
                self.jobs.send(Job::Sync(id)).map_err(|_| anyhow!("indexer stopped"))?;
            }
            FolderSyncMode::Publisher => {
                self.jobs.send(Job::Publish(id)).map_err(|_| anyhow!("indexer stopped"))?;
            }
            FolderSyncMode::Local => {}
        }
        self.folder_info(id)
    }

    /// Publishes the folder's current index to `<folder>/.zoria-index/` as a
    /// base pack (initial or compaction) or compact delta pack.
    pub fn publish_folder_sync(&self, id: i64, app_version: &str) -> Result<SyncReport> {
        let _scan = self.scan.lock();
        self.detached_worker().publish_sync(id, app_version)
    }

    /// Synchronizes a Subscriber folder immediately from `<folder>/.zoria-index/`.
    pub fn sync_folder(&self, id: i64) -> Result<SyncReport> {
        let _scan = self.scan.lock();
        self.detached_worker().sync_subscriber(id)
    }

    /// Configured intranet folder for offline updates (`latest.json` + installer).
    pub fn intranet_update_dir(&self) -> Result<Option<String>> {
        Ok(self.catalog.lock().setting(INTRANET_UPDATE_DIR_SETTING)?.filter(|v| !v.trim().is_empty()))
    }

    pub fn set_intranet_update_dir(&self, dir: Option<&str>) -> Result<Option<String>> {
        let value = dir.map(str::trim).filter(|v| !v.is_empty()).unwrap_or("");
        self.catalog.lock().set_setting(INTRANET_UPDATE_DIR_SETTING, value)?;
        self.intranet_update_dir()
    }

    /// Groups of identical files (same SHA-256 `content_hash`) across indexed folders.
    pub fn duplicates(&self) -> Result<Vec<DuplicateGroup>> {
        self.catalog.lock().duplicates()
    }

    /// Custom institution synonyms text (`a = b, c` per line).
    pub fn custom_synonyms(&self) -> Result<String> {
        Ok(self.catalog.lock().setting(CUSTOM_SYNONYMS_SETTING)?.unwrap_or_default())
    }

    /// Updates custom synonyms in the catalog and activates them immediately.
    pub fn set_custom_synonyms(&self, text: &str) -> Result<String> {
        self.catalog.lock().set_setting(CUSTOM_SYNONYMS_SETTING, text)?;
        self.reload_synonyms()?;
        self.custom_synonyms()
    }

    /// Merges catalog custom synonyms with any `.zoria-index/sozluk.txt`
    /// published inside registered intranet folders.
    fn reload_synonyms(&self) -> Result<()> {
        let (local, folders) = {
            let catalog = self.catalog.lock();
            (
                catalog.setting(CUSTOM_SYNONYMS_SETTING)?.unwrap_or_default(),
                catalog.folder_ids()?,
            )
        };
        let mut combined = local;
        for (_, root) in folders {
            let dict = Path::new(&root).join(crate::sync::SHARED_INDEX_DIR).join("sozluk.txt");
            if let Ok(extra) = std::fs::read_to_string(&dict) {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&extra);
            }
        }
        set_custom_synonyms(&combined);
        Ok(())
    }

    /// Whether embedded images in `.docx` and `.pptx` files are OCR'd.
    pub fn office_image_ocr(&self) -> bool {
        self.extractor.office_image_ocr()
    }

    pub fn set_office_image_ocr(&self, enabled: bool) -> Result<bool> {
        self.catalog
            .lock()
            .set_setting(OFFICE_IMAGE_OCR_SETTING, if enabled { "1" } else { "0" })?;
        self.extractor.set_office_image_ocr(enabled);
        Ok(enabled)
    }

    /// Status of the optional offline ONNX cross-encoder reranker (M4A).
    pub fn rerank_status(&self) -> RerankStatus {
        self.reranker.status()
    }

    /// Configures and persists the optional ONNX cross-encoder reranker folder and toggle.
    pub fn set_reranker(&self, model_dir: Option<&str>, enabled: bool) -> Result<RerankStatus> {
        let dir = model_dir.map(str::trim).filter(|v| !v.is_empty());
        {
            let cat = self.catalog.lock();
            cat.set_setting(RERANKER_DIR_SETTING, dir.unwrap_or(""))?;
            cat.set_setting(RERANKER_ENABLED_SETTING, if enabled { "1" } else { "0" })?;
        }
        self.reranker.configure(dir.map(PathBuf::from), enabled);
        Ok(self.reranker.status())
    }

    /// Status of the optional offline 1.5B–2B local LLM sidecar (M4B).
    pub fn llm_status(&self) -> LlmStatus {
        self.llm.status()
    }

    /// Configures and persists `llama-server` binary + `.gguf` model paths.
    pub fn set_llm_config(&self, config: LlmConfig) -> Result<LlmStatus> {
        let clean = LlmConfig {
            server_path: config.server_path.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            model_path: config.model_path.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        };
        {
            let cat = self.catalog.lock();
            cat.set_setting(LLM_SERVER_PATH_SETTING, clean.server_path.as_deref().unwrap_or(""))?;
            cat.set_setting(LLM_MODEL_PATH_SETTING, clean.model_path.as_deref().unwrap_or(""))?;
        }
        Ok(self.llm.configure(clean))
    }

    /// Stops any running loopback `llama-server` subprocess (called on app exit).
    pub fn stop_llm(&self) {
        self.llm.stop();
    }

    /// Summarizes one indexed document with the optional offline local LLM.
    pub fn summarize_document(&self, path: &str, lang: &str) -> Result<LlmAnswer> {
        let (file_name, pages) = {
            let cat = self.catalog.lock();
            let _ = cat
                .file(path)?
                .ok_or_else(|| EngineError::new("not_indexed", path.to_string()))?;
            let pages: Vec<(usize, String)> = cat
                .pages(path)?
                .into_iter()
                .filter(|p| p.error.is_none() && !p.text.trim().is_empty())
                .map(|p| (p.index, p.text))
                .collect();
            let file_name = Path::new(path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string());
            (file_name, pages)
        };
        self.llm
            .summarize_document(path, &file_name, &pages, lang)
            .map_err(|e| EngineError::new("internal", format!("{e:#}")))
    }

    /// Strict citation-grounded QA over 1–5 selected indexed documents.
    pub fn ask_documents(&self, paths: &[String], question: &str, lang: &str) -> Result<LlmAnswer> {
        let question = question.trim();
        if question.is_empty() {
            return Err(EngineError::new("query_empty", "Question is empty"));
        }
        let terms = query_terms(question);
        let matcher = Matcher::new(&terms, &self.index.options());
        let mut scored_chunks: Vec<(usize, LlmSourceChunk)> = Vec::new();
        {
            let cat = self.catalog.lock();
            for path in paths.iter().take(5) {
                if cat.file(path)?.is_none() {
                    continue;
                }
                let file_name = Path::new(path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.clone());
                let pages = cat.pages(path)?;
                let mut doc_pages: Vec<(usize, usize, String)> = pages
                    .into_iter()
                    .filter(|p| p.error.is_none() && !p.text.trim().is_empty())
                    .map(|p| {
                        let score = matcher.page_ranges(&p.text).len();
                        (score, p.index, p.text)
                    })
                    .collect();
                doc_pages.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                for (score, page, text) in doc_pages.into_iter().take(3) {
                    scored_chunks.push((
                        score,
                        LlmSourceChunk {
                            path: path.clone(),
                            file_name: file_name.clone(),
                            page,
                            text,
                        },
                    ));
                }
            }
        }
        scored_chunks.sort_by(|a, b| b.0.cmp(&a.0));
        let chunks: Vec<LlmSourceChunk> = scored_chunks.into_iter().take(8).map(|(_, c)| c).collect();
        self.llm
            .ask_documents(&chunks, question, lang)
            .map_err(|e| EngineError::new("internal", format!("{e:#}")))
    }

    /// Translates a natural-language query into Zoria Arşiv operator syntax.
    pub fn translate_natural_query(&self, prompt: &str) -> Result<QueryTranslation> {
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Err(EngineError::new("query_empty", "Prompt is empty"));
        }
        self.llm
            .translate_natural_query(prompt)
            .map_err(|e| EngineError::new("internal", format!("{e:#}")))
    }

    /// Evaluates document-level constraints including parenthesized Boolean
    /// trees and multi-token regexes (falling back to catalog page text).
    fn constraint_paths(&self, constraints: &QueryConstraints) -> Result<(Option<HashSet<String>>, HashSet<String>)> {
        self.index.constraint_paths_with(constraints, &|pattern| {
            let Some(re) = compile_safe_regex(pattern) else {
                return Ok(HashSet::new());
            };
            self.catalog.lock().paths_matching_regex(&re)
        })
    }

    /// Changes which kinds a folder indexes. Records of kinds no longer
    /// selected are dropped (queued ahead of any later scan, kept even if a
    /// run is cancelled); newly selected kinds are picked up by a rescan of
    /// the folder. The watcher applies the new selection from its next event.
    pub fn set_folder_kinds(&self, id: i64, kinds: &[FileKind]) -> Result<FolderInfo> {
        let previous = {
            let catalog = self.catalog.lock();
            let previous = catalog
                .folder_kinds(id)?
                .ok_or_else(|| EngineError::new("folder_missing", format!("No folder with id {id}")))?;
            catalog.set_folder_kinds(id, kinds).map_err(|e| match e.to_string().as_str() {
                "kinds_empty" => EngineError::new("kinds_empty", "Select at least one file kind"),
                _ => e,
            })?;
            previous
        };
        let send = |job| self.jobs.send(job).map_err(|_| anyhow!("indexer stopped"));
        if previous.iter().any(|kind| !kinds.contains(kind)) {
            send(Job::Purge(id))?;
        }
        if kinds.iter().any(|kind| !previous.contains(kind)) {
            send(Job::Folder(id))?;
        }
        self.folders()?
            .into_iter()
            .find(|f| f.id == id)
            .ok_or_else(|| anyhow!("folder vanished"))
    }

    /// Asks the running indexing run to stop: no new file starts, running
    /// Tesseract processes are killed, files not finished are not written
    /// (neither as indexed nor as failed) and queued scans are dropped. What
    /// was indexed stays; `IndexProgress.cancelled` reports the outcome and a
    /// rescan continues with the rest. Returns false when nothing was running.
    pub fn cancel_indexing(&self) -> bool {
        let snapshot = {
            let mut progress = self.progress.lock();
            if progress.phase == IndexPhase::Idle {
                return false;
            }
            self.cancel.store(true, Ordering::SeqCst);
            progress.cancelling = true;
            progress.clone()
        };
        (self.on_progress)(&snapshot);
        true
    }

    pub fn remove_folder(&self, id: i64) -> Result<()> {
        // A scan in flight could still `store` this folder's files after
        // the deletion and resurrect them as failures. Cancel it first
        // (bounded: a scan stops within seconds) so the scan lock below is
        // not held for the rest of the run.
        // The run it stops may be scanning other folders too: those resume
        // afterwards (unless the user had already asked to stop).
        let resume = !self.progress.lock().cancelling && self.cancel_indexing();
        let (count, watcher_result) = {
            let _scan = self.scan.lock();
            if self.catalog.lock().index_dirty()? {
                self.detached_worker().rebuild_index()?;
            }
            let folder_path = self.catalog.lock().folder_path(id)?;
            // Acquire the writer before changing SQLite. Its generation
            // trigger still makes a crash after the deletion recoverable.
            let mut writer = self.index.writer().map_err(|e| EngineError::new("index_busy", format!("{e:#}")))?;
            let paths = self.catalog.lock().remove_folder(id)?;
            for path in &paths {
                self.index.delete_path(&writer, path);
                self.vectors.remove(path);
            }
            let generation = self.catalog.lock().index_generation()?;
            writer.commit()?;
            self.index.reload()?;
            self.catalog.lock().mark_index_committed(generation)?;
            let count = self.document_count()?;
            (count, folder_path.map_or(Ok(()), |path| self.unwatch_folder(&path)))
        };
        if resume && !self.catalog.lock().folder_ids()?.is_empty() {
            // Survives the cancel's queue drain (see `settle`).
            let _ = self.jobs.send(Job::Resume);
        }
        // The visible results must refresh after a removal too. Observers
        // may read or search the engine: release catalog, writer and scan
        // locks before calling them. Deletions still changed the index if
        // restarting the watcher failed, so notify before returning that error.
        (self.on_changed)(count);
        watcher_result
    }

    /// Starts the embedding backfill now: files whose text is read but whose
    /// semantic index is pending (a cancel stopped it). Without this they
    /// are finished by the next scan. Returns at once; progress events
    /// report the `embedding` phase.
    pub fn complete_embeddings(&self) -> Result<()> {
        self.jobs.send(Job::Embed).map_err(|_| anyhow!("indexer stopped"))
    }

    pub fn reindex(&self, folder_id: Option<i64>) -> Result<()> {
        // A folder that was missing may be back: watch it again.
        self.restart_watcher()?;
        let job = folder_id.map_or(Job::All, Job::Folder);
        self.jobs.send(job).map_err(|_| anyhow!("indexer stopped"))
    }

    pub fn progress(&self) -> IndexProgress {
        self.progress.lock().clone()
    }

    pub fn failures(&self, folder_id: Option<i64>) -> Result<Vec<FailureInfo>> {
        self.catalog.lock().failures(folder_id)
    }

    /// "Tekrar dene" on unreadable / partly read files: they are read again
    /// now (and by every later scan until they succeed or fail anew).
    pub fn retry_failures(&self, folder_id: Option<i64>) -> Result<usize> {
        let paths = self.catalog.lock().retry_failures(folder_id)?;
        let count = paths.len();
        if count > 0 {
            self.jobs
                .send(Job::Paths(paths.into_iter().map(PathBuf::from).collect()))
                .map_err(|_| anyhow!("indexer stopped"))?;
        }
        Ok(count)
    }

    fn restart_watcher(&self) -> Result<()> {
        let folders = self.catalog.lock().live_folder_ids()?;
        let jobs = self.jobs.clone();
        let mut slot = self.watcher.lock();
        *slot = None;
        if folders.is_empty() {
            self.progress.lock().watching = false;
            return Ok(());
        }
        // Directory events matter too (folder deleted/renamed/moved in), so
        // paths are not filtered here; `Worker::update_paths` classifies them.
        let handler = move |result: DebounceEventResult| {
            if let Ok(events) = result {
                let paths: HashSet<PathBuf> = events
                    .into_iter()
                    .filter(|e| may_change_content(&e.event.kind))
                    .flat_map(|e| e.event.paths.clone())
                    .collect();
                if !paths.is_empty() {
                    let _ = jobs.send(Job::Paths(paths.into_iter().collect()));
                }
            }
        };
        let mut debouncer = new_debouncer_opt::<_, notify::RecommendedWatcher, NoCache>(
            Duration::from_secs(2),
            None,
            handler,
            NoCache,
            notify::Config::default(),
        )?;
        let mut watching = false;
        for (_, folder) in &folders {
            watching |= debouncer.watch(Path::new(folder), RecursiveMode::Recursive).is_ok();
        }
        self.progress.lock().watching = watching;
        *slot = Some(debouncer);
        Ok(())
    }

    /// Starts watching one more folder without rebuilding the watcher.
    fn watch_folder(&self, path: &str) -> Result<()> {
        {
            let mut slot = self.watcher.lock();
            if let Some(debouncer) = slot.as_mut() {
                let ok = debouncer.watch(Path::new(path), RecursiveMode::Recursive).is_ok();
                let mut progress = self.progress.lock();
                progress.watching |= ok;
                return Ok(());
            }
        }
        self.restart_watcher()
    }

    /// Stops watching a removed folder; the others keep their watches.
    fn unwatch_folder(&self, path: &str) -> Result<()> {
        let remaining = self.catalog.lock().folder_ids()?.len();
        let mut slot = self.watcher.lock();
        if remaining == 0 {
            *slot = None;
            self.progress.lock().watching = false;
        } else if let Some(debouncer) = slot.as_mut() {
            // A folder that went missing was never watched: nothing to undo.
            let _ = debouncer.unwatch(Path::new(path));
        }
        Ok(())
    }

    /// Hybrid ranking switches (eval A/B); defaults are lab-measured.
    pub fn hybrid_options(&self) -> HybridOptions {
        *self.hybrid.read()
    }

    pub fn set_hybrid_options(&self, options: HybridOptions) {
        *self.hybrid.write() = options;
    }

    /// Embedder verdict, same contract as `ocr_status`.
    pub fn semantic_status(&self) -> Result<String, String> {
        match &self.embedder {
            Some(embedder) => embedder.check(),
            None => Err("No embedding model is bundled".into()),
        }
    }

    /// Chunks currently in the vector index (diagnostics/tests).
    pub fn vector_chunk_count(&self) -> usize {
        self.vectors.chunk_count()
    }

    pub fn search(&self, request: &SearchRequest) -> Result<SearchResponse> {
        Ok(self.search_timed(request)?.0)
    }

    /// `search` plus how long each stage took (`SearchTiming`); the results
    /// are the same. `ARSIV_SEARCH_TIMING=1` prints the stages to stderr.
    pub fn search_timed(&self, request: &SearchRequest) -> Result<(SearchResponse, SearchTiming)> {
        self.search_window(request, request.limit.clamp(1, 200), usize::MAX)
    }

    /// Every result of `request` (from `offset`, up to `EXPORT_MAX_ROWS`)
    /// written to `dest` as Excel or CSV, in the requested order. Returns
    /// the number of rows written.
    pub fn export_results(
        &self,
        request: &SearchRequest,
        format: crate::export::ExportFormat,
        labels: &crate::export::ExportLabels,
        dest: &Path,
    ) -> Result<usize> {
        let (response, _) = self.search_window(request, EXPORT_MAX_ROWS, EXPORT_EXCERPT_ROWS)?;
        crate::export::write(dest, format, &response.hits, labels).map_err(|e| EngineError::new("export_failed", format!("{e:#}")))?;
        Ok(response.hits.len())
    }

    /// The search behind `search_timed` and `export_results`: `limit`
    /// results from `request.offset`, excerpts for the first
    /// `excerpt_rows` of them.
    fn search_window(&self, request: &SearchRequest, limit: usize, excerpt_rows: usize) -> Result<(SearchResponse, SearchTiming)> {
        let started = Instant::now();
        let print = std::env::var_os("ARSIV_SEARCH_TIMING").is_some();
        let mut timing = SearchTiming::default();
        let mut stage = Instant::now();
        let mut lap = |slot: &mut f64| {
            let now = Instant::now();
            *slot = ms(now - stage);
            stage = now;
        };
        // Operators (+/-, VE/VEYA/DEĞİL, YAKIN/n, wildcards) become
        // file-level constraints; the rest ranks exactly like a plain query.
        let parsed = crate::query::parse(&request.query);
        let query: &str = &parsed.text;
        let sized = request.min_size.is_some() || request.max_size.is_some();
        let scoped = request.folder_id.is_some();
        let constrained = !parsed.constraints.is_empty() || sized || scoped;
        if query_terms(query).is_empty() {
            // `tür:pdf tarih:2024`, `yazar:ayşe`, `/E-\d+-\d+/`: fields/regexes alone list files.
            if parsed.constraints.fields.is_empty()
                && parsed.constraints.regexes.is_empty()
                && parsed.constraints.expr.is_none()
            {
                return Err(EngineError::new("query_empty", "Query has no searchable words"));
            }
            return self.field_window(request, &parsed.constraints, limit, excerpt_rows, started);
        }
        let filter = SearchFilter {
            kinds: &request.kinds,
            modified_after: request.modified_after,
            modified_before: request.modified_before,
            extra: &parsed.extra,
        };
        let hybrid = *self.hybrid.read();
        // The vector side only fuses when an embedder is live and the vector
        // index has something to compare against; otherwise pure BM25.
        // Number/code lookups (`1548`, `ÖR-CAHNFY-27454`) keep the vector side
        // too: vector-only look-alikes are dropped in `fused_hits`, but the
        // vector ranks still reorder the BM25 matches. OCR garbles codes
        // (`ÖR-BEĞUNF-66337` read as `ÖRMEĞUNE 66VT`), and skipping the vector
        // side dropped that lab query out of the top 10 (found in review).
        let vector_query = if hybrid.vec_weight > 0.0 && !self.vectors.is_empty() {
            self.embedder.as_ref().and_then(|embedder| {
                let text = query.replace(['"', '“', '”'], " ");
                embedder.embed_query(text.trim()).ok()
            })
        } else {
            None
        };
        lap(&mut timing.embed);
        // Fusion and filename promotion must see a stable candidate union,
        // independent of the requested page. Pure BM25 keeps bounded retrieval.
        let sorted = request.sort != SearchSort::Relevance;
        let depth = if vector_query.is_some() || constrained || sorted {
            usize::MAX
        } else {
            request.offset.saturating_add(limit)
        };
        let mut results = self.index.search_counted(query, &filter, depth)?;
        let (mut allowed, ruled_out) = if parsed.constraints.is_empty() {
            (None, HashSet::new())
        } else {
            self.constraint_paths(&parsed.constraints)?
        };
        if sized {
            let in_range = self.catalog.lock().paths_in_size(request.min_size, request.max_size)?;
            allowed = Some(match allowed.take() {
                Some(current) => current.intersection(&in_range).cloned().collect(),
                None => in_range,
            });
        }
        if let Some(folder_id) = request.folder_id {
            let in_folder = self.catalog.lock().paths_in_folder(folder_id)?;
            allowed = Some(match allowed.take() {
                Some(current) => current.intersection(&in_folder).cloned().collect(),
                None => in_folder,
            });
        }
        let permitted = |path: &str| !ruled_out.contains(path) && allowed.as_ref().is_none_or(|set| set.contains(path));
        if constrained {
            results.hits.retain(|hit| permitted(&hit.path));
            results.matched_paths.retain(|path| permitted(path));
            results.total_files = results.matched_paths.len();
        }
        lap(&mut timing.bm25);
        let matcher = Matcher::with_regexes(&query_terms(query), &self.index.options(), &parsed.constraints.regexes);
        // A quoted phrase is exact-only: the BM25 side enforces it, so
        // vector-only candidates must not bypass it.
        let phrase_required = !quoted_phrases(query).is_empty();
        // Keyword confidence of the BM25 head (see HybridOptions::head_coverage).
        // Page text read for coverage is a bounded blob-prefix on huge pages
        // and is reused for the snippet pass: a multi-MB log page is never
        // fully decoded on the search path.
        let mut page_texts: HashMap<(String, usize), PageRead> = HashMap::new();
        let coverage = if vector_query.is_some() && hybrid.head_coverage > 0.0 {
            self.head_coverage(query, &results, &hybrid, &mut page_texts, &mut timing)
        } else {
            Vec::new()
        };
        lap(&mut timing.coverage);
        let catalog = self.catalog_timed(&mut timing.catalog_wait);
        let ranked = self.fused_hits(
            &catalog,
            query,
            &page_texts,
            &results,
            &coverage,
            vector_query.as_deref(),
            &filter,
            &hybrid,
            phrase_required,
            usize::MAX,
            &mut timing.vectors,
        );
        // Distinct matching files: BM25 matches plus vector candidates that
        // matched no BM25 term.
        let mut ranked = ranked;
        if constrained {
            ranked.retain(|hit| permitted(&hit.path));
        }
        let mut total = results.total_files
            + if vector_query.is_some() {
                ranked.iter().filter(|h| !results.matched_paths.contains(&h.path)).count()
            } else {
                0
            };
        // File-name matches the content side did not find (a photo with no
        // text, "IMG_2023…", a scan named after its subject) come first,
        // newest first: every query word is in the name, which is the
        // strongest signal a user gives. A quoted phrase stays content-only.
        let mut name_only: HashSet<String> = HashSet::new();
        if !phrase_required {
            let words: Vec<String> = query_terms(query)
                .iter()
                .map(|t| crate::turkish::ascii_fold(t).replace(['\'', '’'], ""))
                .filter(|w| !w.is_empty())
                .collect();
            let shown: HashSet<&str> = ranked.iter().map(|h| h.path.as_str()).collect();
            let numeric = crate::index::NumericRequirements::new(query);
            let mut named: Vec<(String, i64)> = catalog
                .files_named(&words)?
                .into_iter()
                .filter(|(path, kind, modified)| {
                    !results.matched_paths.contains(path)
                        && !shown.contains(path.as_str())
                        && permitted(path)
                        && numeric.matches_filename(Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or(""))
                        && (filter.kinds.is_empty() || filter.kinds.contains(kind))
                        && filter.modified_after.is_none_or(|after| *modified >= after)
                        && filter.modified_before.is_none_or(|before| *modified <= before)
                })
                .map(|(path, _, modified)| (path, modified))
                .collect();
            named.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            total += named.len();
            let mut first: Vec<FusedHit> = Vec::with_capacity(named.len() + ranked.len());
            for (path, _) in named {
                name_only.insert(path.clone());
                first.push(FusedHit { path, page: 0, score: 0.0, semantic_only: false });
            }
            first.append(&mut ranked);
            ranked = first;
        }
        if sorted {
            sort_hits(&mut ranked, request.sort, &catalog.sort_keys()?);
        }
        // Optional per-hit NTFS read-access check for mixed-ACL shared folders.
        let acl_roots = catalog.acl_checked_folders()?;
        if !acl_roots.is_empty() {
            let acl_norm: Vec<String> = acl_roots.iter().map(|r| normalize_folder(r)).collect();
            let before = ranked.len();
            ranked.retain(|hit| {
                let key = normalize_folder(&hit.path);
                if acl_norm.iter().any(|root| is_within(&key, root)) {
                    std::fs::File::open(&hit.path).is_ok()
                } else {
                    true
                }
            });
            total = total.saturating_sub(before - ranked.len());
        }
        // Optional offline ONNX cross-encoder reranking for natural-language queries
        // when Relevance order is active (never slows exact/code lookups).
        if !sorted && self.reranker.is_enabled() && !is_code_query(query) && ranked.len() > 1 {
            let _ = rerank_candidates(&mut ranked, query, DEFAULT_RERANK_TOP_K, self.reranker.as_ref(), |hit| {
                catalog
                    .page_text_prefix(&hit.path, hit.page, 4096)
                    .ok()
                    .flatten()
                    .map(|(text, _)| text)
                    .unwrap_or_default()
            });
        }
        lap(&mut timing.fusion);
        let mut hits = Vec::new();
        // Identical files (same content_hash, e.g. logcat dumps kept in two
        // folders) get one snippet computation each — the text, the scan and
        // the highlights are the same work done twice otherwise.
        let mut snippet_cache: HashMap<(String, usize), Vec<(String, Vec<(usize, usize)>)>> = HashMap::new();
        for (row, hit) in ranked.into_iter().skip(request.offset).take(limit).enumerate() {
            let hit_started = Instant::now();
            let Some(record) = catalog.file(&hit.path)? else { continue };
            let mut found = Vec::new();
            if row >= excerpt_rows {
                hits.push(SearchHit {
                    file_name: Path::new(&hit.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    folder: Path::new(&hit.path).parent().map(path_key).unwrap_or_default(),
                    name_only: name_only.contains(&hit.path),
                    hit_count: 0,
                    matched_pages: 0,
                    path: hit.path,
                    kind: record.kind,
                    size: record.size,
                    modified: record.modified,
                    page_count: record.page_count,
                    low_confidence_pages: record.low_confidence_pages,
                    ocr_pages: record.ocr_pages,
                    failed_pages: record.failed_pages,
                    semantic_only: hit.semantic_only,
                    score: hit.score,
                    snippets: Vec::new(),
                });
                continue;
            }
            let dedup = record.content_hash.clone().unwrap_or_else(|| hit.path.clone());
            if let Some(cached) = snippet_cache.get(&(dedup.clone(), hit.page)) {
                found = cached.iter().map(|(text, highlights)| Snippet { page: Some(hit.page), text: text.clone(), highlights: highlights.clone() }).collect();
            } else {
                let mut read = match page_texts.remove(&(hit.path.clone(), hit.page)) {
                    Some(read) => Some(read),
                    // The snippet pass only ever scans the first 256 KiB plus
                    // anchor-located far matches, so a multi-MB page is read
                    // incrementally (blob API) instead of one big decode.
                    None => {
                        let t = Instant::now();
                        let r = catalog.page_text_prefix(&hit.path, hit.page, SNIPPET_READ_BYTES)?.map(|(text, truncated)| PageRead { text, truncated });
                        if print {
                            eprintln!("    read {:?} {:.1} ms", hit.path, ms(t.elapsed()));
                        }
                        r
                    },
                };
                if let Some(read) = read.take() {
                    // Vector-only results need context, without spending time
                    // searching a page for terms BM25 did not find.
                    let excerpts = if hit.semantic_only || name_only.contains(&hit.path) {
                        lead_snippet(&read.text, SNIPPET_WIDTH)
                    } else {
                        let complete = if read.truncated {
                            read.text.rfind(char::is_whitespace).map_or("", |end| &read.text[..end])
                        } else {
                            &read.text
                        };
                        let excerpts = snippets(complete, &matcher, 2, SNIPPET_WIDTH);
                        if read.truncated && excerpts.iter().all(|(_, ranges)| ranges.is_empty()) {
                            Self::tail_snippets(&catalog, &hit.path, hit.page, read.text.len(), &matcher)?
                                .unwrap_or(excerpts)
                        } else {
                            excerpts
                        }
                    };
                    if print {
                        eprintln!("    scan {:?} {:.1} ms", hit.path, ms(hit_started.elapsed()));
                    }
                    for (text, highlights) in excerpts {
                        found.push(Snippet { page: Some(hit.page), text, highlights });
                    }
                }
                snippet_cache.insert((dedup, hit.page), found.iter().map(|s| (s.text.clone(), s.highlights.clone())).collect());
            }
            if print {
                eprintln!("  hit {:?} p{} {:.1} ms", hit.path, hit.page, ms(hit_started.elapsed()));
            }
            let path = Path::new(&hit.path);
            let is_name_only = name_only.contains(&hit.path);
            let (hit_count, matched_pages) = if hit.semantic_only || is_name_only {
                (0, 0)
            } else {
                count_doc_matches(&catalog, &hit.path, record.page_count, &matcher)
            };
            hits.push(SearchHit {
                file_name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                folder: path.parent().map(path_key).unwrap_or_default(),
                path: hit.path,
                kind: record.kind,
                size: record.size,
                modified: record.modified,
                page_count: record.page_count,
                low_confidence_pages: record.low_confidence_pages,
                ocr_pages: record.ocr_pages,
                failed_pages: record.failed_pages,
                semantic_only: hit.semantic_only,
                name_only: is_name_only,
                hit_count,
                matched_pages,
                score: hit.score,
                snippets: found,
            });
        }
        drop(catalog);
        lap(&mut timing.snippets);
        timing.total = ms(started.elapsed());
        if print {
            eprintln!(
                "search-timing query={:?} total={:.1} embed={:.1} bm25={:.1} coverage={:.1} fusion={:.1} vectors={:.1} snippets={:.1} catalog_wait={:.1}",
                request.query, timing.total, timing.embed, timing.bm25, timing.coverage, timing.fusion, timing.vectors, timing.snippets, timing.catalog_wait
            );
        }
        Ok((SearchResponse { total, hits, took_ms: started.elapsed().as_millis() as u64 }, timing))
    }

    /// A query of fields only: every file the fields allow, newest first
    /// (or in the requested order). A `tarih:` hit opens on the first page
    /// that writes a day in the range, with those dates marked.
    fn field_window(
        &self,
        request: &SearchRequest,
        constraints: &QueryConstraints,
        limit: usize,
        excerpt_rows: usize,
        started: Instant,
    ) -> Result<(SearchResponse, SearchTiming)> {
        let mut timing = SearchTiming::default();
        let (allowed, ruled_out) = self.constraint_paths(constraints)?;
        let mut allowed = allowed.unwrap_or_default();
        allowed.retain(|path| !ruled_out.contains(path));
        if request.min_size.is_some() || request.max_size.is_some() {
            let in_range = self.catalog.lock().paths_in_size(request.min_size, request.max_size)?;
            allowed.retain(|path| in_range.contains(path));
        }
        if let Some(folder_id) = request.folder_id {
            let in_folder = self.catalog.lock().paths_in_folder(folder_id)?;
            allowed.retain(|path| in_folder.contains(path));
        }
        let regex_matcher = (!constraints.regexes.is_empty())
            .then(|| Matcher::with_regexes(&[], &self.index.options(), &constraints.regexes));
        let date_ranges: Vec<(i64, i64)> = constraints
            .fields
            .iter()
            .filter_map(|field| match field {
                FieldFilter::TextDate(first, last) => Some((*first, *last)),
                _ => None,
            })
            .collect();
        let catalog = self.catalog_timed(&mut timing.catalog_wait);
        let mut records: Vec<FileRecord> = Vec::with_capacity(allowed.len());
        for path in &allowed {
            let Some(record) = catalog.file(path)? else { continue };
            if (request.kinds.is_empty() || request.kinds.contains(&record.kind))
                && request.modified_after.is_none_or(|after| record.modified >= after)
                && request.modified_before.is_none_or(|before| record.modified <= before)
            {
                records.push(record);
            }
        }
        records.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.path.cmp(&b.path)));
        let mut ranked: Vec<FusedHit> =
            records.iter().map(|r| FusedHit { path: r.path.clone(), page: 0, score: 0.0, semantic_only: false }).collect();
        if request.sort != SearchSort::Relevance {
            sort_hits(&mut ranked, request.sort, &catalog.sort_keys()?);
        }
        let acl_roots = catalog.acl_checked_folders()?;
        if !acl_roots.is_empty() {
            let acl_norm: Vec<String> = acl_roots.iter().map(|r| normalize_folder(r)).collect();
            ranked.retain(|hit| {
                let key = normalize_folder(&hit.path);
                if acl_norm.iter().any(|root| is_within(&key, root)) {
                    std::fs::File::open(&hit.path).is_ok()
                } else {
                    true
                }
            });
        }
        let total = ranked.len();
        let by_path: HashMap<&str, &FileRecord> = records.iter().map(|r| (r.path.as_str(), r)).collect();
        let mut hits = Vec::new();
        for (row, hit) in ranked.into_iter().skip(request.offset).take(limit).enumerate() {
            let Some(record) = by_path.get(hit.path.as_str()) else { continue };
            let mut found = Vec::new();
            let mut hit_count = 0usize;
            let mut matched_pages = 0usize;
            if row < excerpt_rows {
                let mut page = None;
                if let Some(matcher) = &regex_matcher {
                    (hit_count, matched_pages) = count_doc_matches(&catalog, &hit.path, record.page_count, matcher);
                    for index in 0..record.page_count.clamp(0, 64) as usize {
                        let Some((text, _)) = catalog.page_text_prefix(&hit.path, index, SNIPPET_READ_BYTES)? else { continue };
                        let excerpts = snippets(&text, matcher, 2, SNIPPET_WIDTH);
                        if excerpts.iter().any(|(_, ranges)| !ranges.is_empty()) {
                            for (excerpt, highlights) in excerpts {
                                found.push(Snippet { page: Some(index), text: excerpt, highlights });
                            }
                            page = Some(index);
                            break;
                        }
                    }
                }
                if page.is_none() && !date_ranges.is_empty() {
                    for index in 0..record.page_count.clamp(0, FIELD_SNIPPET_PAGES) as usize {
                        let Some((text, _)) = catalog.page_text_prefix(&hit.path, index, SNIPPET_READ_BYTES)? else { continue };
                        if let Some((excerpt, highlights)) = date_snippet(&text, &date_ranges, SNIPPET_WIDTH) {
                            found.push(Snippet { page: Some(index), text: excerpt, highlights });
                            page = Some(index);
                            break;
                        }
                    }
                }
                if page.is_none() {
                    if let Some((text, _)) = catalog.page_text_prefix(&hit.path, 0, SNIPPET_READ_BYTES)? {
                        for (text, highlights) in lead_snippet(&text, SNIPPET_WIDTH) {
                            found.push(Snippet { page: Some(0), text, highlights });
                        }
                    }
                }
            }
            let path = Path::new(&hit.path);
            hits.push(SearchHit {
                file_name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                folder: path.parent().map(path_key).unwrap_or_default(),
                path: hit.path.clone(),
                kind: record.kind,
                size: record.size,
                modified: record.modified,
                page_count: record.page_count,
                low_confidence_pages: record.low_confidence_pages,
                ocr_pages: record.ocr_pages,
                failed_pages: record.failed_pages,
                semantic_only: false,
                name_only: false,
                hit_count,
                matched_pages,
                score: 0.0,
                snippets: found,
            });
        }
        drop(catalog);
        timing.total = ms(started.elapsed());
        Ok((SearchResponse { total, hits, took_ms: started.elapsed().as_millis() as u64 }, timing))
    }

    /// The catalog lock, adding the time spent waiting for it to `wait` (ms).
    fn catalog_timed(&self, wait: &mut f64) -> parking_lot::MutexGuard<'_, Catalog> {
        let asked = Instant::now();
        let guard = self.catalog.lock();
        *wait += ms(asked.elapsed());
        guard
    }

    /// IDF coverage of the first `bm25_head` BM25 hits: each query term is
    /// weighted by how few files contain it (unfiltered corpus statistic),
    /// and a hit scores the weight share of the terms its page contains.
    fn head_coverage(
        &self,
        query: &str,
        results: &SearchResults,
        hybrid: &HybridOptions,
        page_texts: &mut HashMap<(String, usize), PageRead>,
        timing: &mut SearchTiming,
    ) -> Vec<f32> {
        let terms = query_terms(query);
        let head = hybrid.bm25_head.min(results.hits.len());
        if terms.len() < 2 || head == 0 {
            // One known word: any page that matched it covers the query.
            return Vec::new();
        }
        let everything = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let counts_started = Instant::now();
        let term_files: Vec<usize> = terms
            .iter()
            .map(|t| {
                let started = Instant::now();
                let files = self.index.count_files(t, &everything).unwrap_or(0);
                timing.coverage_terms.push((t.clone(), ms(started.elapsed())));
                files
            })
            .collect();
        timing.coverage_counts += ms(counts_started.elapsed());
        let files = {
            let catalog = self.catalog_timed(&mut timing.catalog_wait);
            let started = Instant::now();
            let files = catalog.document_count().unwrap_or(0).max(0) as usize;
            timing.coverage_reads += ms(started.elapsed());
            files
        };
        let weights = term_weights(&term_files, files.max(1));
        let options = self.index.options();
        let matchers: Vec<Matcher> = terms.iter().map(|t| Matcher::new(std::slice::from_ref(t), &options)).collect();
        let catalog = self.catalog_timed(&mut timing.catalog_wait);
        results.hits[..head]
            .iter()
            .map(|hit| {
                let started = Instant::now();
                let read = catalog.page_text_prefix(&hit.path, hit.page, SNIPPET_READ_BYTES);
                timing.coverage_reads += ms(started.elapsed());
                timing.coverage_page_reads += 1;
                match read {
                    Ok(Some((text, truncated))) => {
                        timing.coverage_bytes += text.len();
                        let started = Instant::now();
                        let covered = idf_coverage(&weights, &terms_present(&text, &matchers));
                        timing.coverage_match += ms(started.elapsed());
                        page_texts.insert((hit.path.clone(), hit.page), PageRead { text, truncated });
                        covered
                    }
                    _ => 1.0,
                }
            })
            .collect()
    }

    /// BM25 hits fused with vector candidates (RRF). When the query carries
    /// a required (quoted) phrase, vector candidates that matched no BM25
    /// clause are dropped before fusion: an exact-match requirement must not
    /// be bypassed by semantic similarity alone.
    #[allow(clippy::too_many_arguments)]
    fn fused_hits(
        &self,
        catalog: &Catalog,
        query_text: &str,
        page_texts: &HashMap<(String, usize), PageRead>,
        results: &SearchResults,
        coverage: &[f32],
        vector_query: Option<&[f32]>,
        filter: &SearchFilter,
        hybrid: &HybridOptions,
        phrase_required: bool,
        needed: usize,
        vectors_ms: &mut f64,
    ) -> Vec<FusedHit> {
        let Some(query) = vector_query else {
            return results
                .hits
                .iter()
                .map(|hit| FusedHit { path: hit.path.clone(), page: hit.page, score: hit.score, semantic_only: false })
                .collect();
        };
        let scan = Instant::now();
        let mut vectors = self.vectors.search(query, filter, hybrid);
        *vectors_ms = ms(scan.elapsed());
        if phrase_required {
            vectors.retain(|hit| results.matched_paths.contains(hit.path.as_str()));
        }
        // A number/code lookup is exact: files that match none of its words
        // are look-alikes, not answers (HybridOptions::code_vec_only_cosine).
        if is_code_query(query_text) {
            vectors.retain(|hit| {
                results.matched_paths.contains(hit.path.as_str()) || hit.score >= hybrid.code_vec_only_cosine
            });
        }
        if hybrid.short_text_chars > 0 && hybrid.short_text_penalty > 0.0 {
            for hit in vectors.iter_mut() {
                // The stored `chars` column measures the page: a page already
                // loaded for coverage is only a prefix there, so the penalty
                // counts its read length plus a "truncated" tail flag.
                let chars = match page_texts.get(&(hit.path.clone(), hit.page)) {
                    Some(read) => read.text.chars().count() + read.truncated as usize,
                    None => catalog.page_chars(&hit.path, hit.page).ok().flatten().unwrap_or(0),
                };
                hit.score = short_text_adjusted(hit.score, chars, hybrid);
            }
            vectors.retain(|hit| hit.score >= hybrid.min_cosine);
            vectors.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
        }
        fuse(&results.hits, coverage, &vectors, hybrid, needed)
    }

    /// Read rare far-tail matches incrementally, without decoding or retaining
    /// an entire multi-megabyte page for each search result.
    fn tail_snippets(
        catalog: &Catalog,
        path: &str,
        page: usize,
        prefix_bytes: usize,
        matcher: &Matcher,
    ) -> Result<Option<Vec<(String, Vec<(usize, usize)>)>>> {
        const OVERLAP: usize = 4096;
        let mut from = prefix_bytes.saturating_sub(OVERLAP);
        loop {
            let Some((text, truncated)) = catalog.page_text_slice(path, page, from, SNIPPET_READ_BYTES)? else {
                return Ok(None);
            };
            if text.is_empty() {
                return Ok(None);
            }
            // A window may cut a token at either edge. Never report a
            // partial token as an exact, inflected or fuzzy match.
            let start = if from == 0 { 0 } else {
                text.find(char::is_whitespace).map_or(text.len(), |at| at + text[at..].chars().next().map_or(0, char::len_utf8))
            };
            let end = if truncated { text.rfind(char::is_whitespace).unwrap_or(0) } else { text.len() };
            if start < end {
                let excerpts = snippets(&text[start..end], matcher, 2, SNIPPET_WIDTH);
                if excerpts.iter().any(|(_, ranges)| !ranges.is_empty()) {
                    return Ok(Some(excerpts));
                }
            }
            if !truncated {
                return Ok(None);
            }
            from = from.saturating_add(text.len().saturating_sub(OVERLAP).max(1));
        }
    }

    pub fn document(&self, path: &str, query: &str) -> Result<DocumentView> {
        // Highlight what the search looked for, not its operators or
        // excluded words.
        let parsed = crate::query::parse(query);
        let query: &str = &parsed.text;
        let catalog = self.catalog.lock();
        let record = catalog
            .file(path)?
            .ok_or_else(|| EngineError::new("not_indexed", path.to_string()))?;
        let matcher = Matcher::with_regexes(&query_terms(query), &self.index.options(), &parsed.constraints.regexes);
        let pages = catalog
            .pages(path)?
            .into_iter()
            .map(|page| {
                // Bounded on multi-MB pages (Matcher::page_ranges).
                let highlights = utf16_ranges(&page.text, &matcher.page_ranges(&page.text));
                PageView {
                    low_confidence: is_low_confidence(&page, LOW_CONFIDENCE_FLOOR),
                    index: page.index,
                    source: page.source,
                    confidence: page.confidence,
                    highlights,
                    error: page.error,
                    text: page.text,
                }
            })
            .collect();
        Ok(DocumentView {
            file_name: Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            path: record.path,
            kind: record.kind,
            size: record.size,
            modified: record.modified,
            pages,
        })
    }

    /// Copies the file inside an indexed archive that page `page` comes
    /// from into a new folder under the system temp folder and returns its
    /// path, for its own program to open. The copy is read-only (changes
    /// would not reach the archive); copies older than a day are removed on
    /// the next call.
    pub fn extract_archive_member(&self, path: &str, page: usize) -> Result<PathBuf> {
        let (record, pages) = {
            let catalog = self.catalog.lock();
            let record = catalog.file(path)?.ok_or_else(|| EngineError::new("not_indexed", path.to_string()))?;
            let pages = catalog.pages(path)?;
            (record, pages)
        };
        if record.kind != FileKind::Archive {
            return Err(EngineError::new("member_unavailable", format!("Not an archive: {}", record.kind.as_str())));
        }
        let member = crate::extract::archive_member_for_page(&pages, page)
            .ok_or_else(|| EngineError::new("member_unavailable", format!("Page {} is not from a file inside the archive", page + 1)))?;
        if !Path::new(path).is_file() {
            return Err(EngineError::new("file_missing", path.to_string()));
        }
        let root = std::env::temp_dir().join("Zoria Arşiv").join("arşivden açılan");
        remove_old_copies(&root, Duration::from_secs(24 * 60 * 60));
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = root.join(format!("{}-{nanos}", std::process::id()));
        let file = crate::extract::extract_archive_member(Path::new(path), &member, &dir).map_err(|e| {
            let _ = std::fs::remove_dir_all(&dir);
            EngineError::new("member_unavailable", format!("{e:#}"))
        })?;
        if let Ok(meta) = std::fs::metadata(&file) {
            let mut permissions = meta.permissions();
            permissions.set_readonly(true);
            let _ = std::fs::set_permissions(&file, permissions);
        }
        Ok(file)
    }

    /// Removes temporary read-only copies extracted from archives by this
    /// process (called on app exit so sensitive files do not linger in %TEMP%).
    pub fn cleanup_archive_temp_copies() {
        let root = std::env::temp_dir().join("Zoria Arşiv").join("arşivden açılan");
        let prefix = format!("{}-", std::process::id());
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    let path = entry.path();
                    // Clear read-only attribute on extracted files before removing.
                    if let Ok(inner) = std::fs::read_dir(&path) {
                        for file in inner.flatten() {
                            if let Ok(meta) = file.metadata() {
                                let mut perm = meta.permissions();
                                perm.set_readonly(false);
                                let _ = std::fs::set_permissions(file.path(), perm);
                            }
                        }
                    }
                    let _ = std::fs::remove_dir_all(&path);
                }
            }
        }
        let _ = std::fs::remove_dir(&root);
    }

    /// Page `page` of an indexed PDF or image, rendered `width` px wide
    /// (clamped to 200–2400) as JPEG. Recently used pages come from an LRU
    /// cache keyed by path, page, width and the indexed mtime.
    pub fn page_image(&self, path: &str, page: usize, width: u32) -> Result<PageImage> {
        let record = self
            .catalog
            .lock()
            .file(path)?
            .ok_or_else(|| EngineError::new("not_indexed", path.to_string()))?;
        if !matches!(record.kind, FileKind::Pdf | FileKind::Image) {
            return Err(EngineError::new("preview_unavailable", format!("No page image for {} files", record.kind.as_str())));
        }
        if page as i64 >= record.page_count {
            return Err(EngineError::new("preview_unavailable", format!("Page {} of {}", page + 1, record.page_count)));
        }
        let width = width.clamp(PAGE_IMAGE_MIN_WIDTH, PAGE_IMAGE_MAX_WIDTH);
        let key = (path.to_string(), page, width, record.modified, record.modified_subsec);
        if let Some(hit) = self.page_images.lock().get(&key) {
            return Ok(PageImage::clone(hit));
        }
        if !Path::new(path).is_file() {
            return Err(EngineError::new("file_missing", path.to_string()));
        }
        let image = self
            .extractor
            .page_image(Path::new(path), record.kind, page, width)
            .map_err(|e| EngineError::new("preview_unavailable", format!("{e:#}")))?;
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85).encode_image(&image)?;
        use base64::Engine as _;
        let rendered = PageImage {
            page,
            width: image.width(),
            height: image.height(),
            data_url: format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(&jpeg)),
        };
        self.page_images.lock().put(key, Arc::new(rendered.clone()));
        Ok(rendered)
    }

    /// The query's matches on one scanned page as boxes over its image (see
    /// `PageMatches`). Only pages that were read by OCR have boxes; the
    /// first call per page reads it again with Tesseract (seconds), later
    /// calls with another query reuse its words.
    pub fn page_matches(&self, path: &str, page: usize, query: &str) -> Result<PageMatches> {
        let parsed = crate::query::parse(query);
        let terms = query_terms(&parsed.text);
        let none = PageMatches { page, boxes: Vec::new() };
        let (record, source) = {
            let catalog = self.catalog.lock();
            let record = catalog.file(path)?.ok_or_else(|| EngineError::new("not_indexed", path.to_string()))?;
            if !matches!(record.kind, FileKind::Pdf | FileKind::Image) || page as i64 >= record.page_count {
                return Ok(none);
            }
            let source = catalog.pages(path)?.into_iter().find(|p| p.index == page).map(|p| (p.source, p.error.is_none()));
            (record, source)
        };
        if (terms.is_empty() && parsed.constraints.regexes.is_empty()) || source != Some((TextSource::Ocr, true)) {
            return Ok(none);
        }
        let key = (path.to_string(), page, record.modified, record.modified_subsec);
        let cached = self.page_words.lock().get(&key).cloned();
        let words = match cached {
            Some(words) => words,
            None => {
                // Fast path: word boxes saved during initial OCR (or imported
                // from a `.zarsiv` pack) avoid re-running Tesseract or touching SMB.
                let stored = self.catalog.lock().page_words(path, page).ok().flatten();
                let words = match stored {
                    Some(words) => Arc::new(words),
                    None => {
                        if !Path::new(path).is_file() {
                            return Err(EngineError::new("file_missing", path.to_string()));
                        }
                        let words = self
                            .extractor
                            .page_words(Path::new(path), record.kind, page)
                            .map_err(|e| EngineError::new("preview_unavailable", format!("{e:#}")))?;
                        let _ = self.catalog.lock().set_page_words(path, page, &words);
                        Arc::new(words)
                    }
                };
                self.page_words.lock().put(key, Arc::clone(&words));
                words
            }
        };
        let matcher = Matcher::with_regexes(&terms, &self.index.options(), &parsed.constraints.regexes);
        Ok(PageMatches { page, boxes: matched_boxes(&words, &matcher) })
    }

    /// Per-page skew estimates of a PDF/image (deskew diagnostics).
    pub fn skew_estimates(&self, path: &Path, dump: Option<&Path>) -> Result<Vec<Option<f32>>> {
        self.extractor.skew_estimates(path, dump)
    }

    /// Synchronous full index of one folder (used by the evaluation CLI).
    pub fn index_folder_blocking(&self, path: &str, on_progress: &(dyn Fn(&IndexProgress) + Sync)) -> Result<i64> {
        self.wait_ready();
        let worker = self.detached_worker();
        // The scan lock keeps this indivisible against the worker's own
        // queued scans — the same product guarantee the job channel gives
        // the app, which the blocking path used to bypass.
        let _scan = self.scan.lock();
        let id = self.ensure_folder(path)?;
        let registered = self.catalog.lock().folder_path(id)?.ok_or_else(|| anyhow!("folder vanished"))?;
        worker.scan_folders(&[(id, registered)], Some(on_progress))?;
        Ok(id)
    }

    /// Registers `path` unless already known (the eval CLI reuses copied
    /// data dirs); the two-step catalog guard drop before the
    /// `folder_duplicate` arm is required by the non-reentrant mutex.
    fn ensure_folder(&self, path: &str) -> Result<i64> {
        let added = self.catalog.lock().add_folder(path);
        match added {
            Ok(id) => Ok(id),
            Err(e) if e.to_string() == "folder_duplicate" => self.catalog.lock().folder_id(path)?.ok_or(e),
            Err(e) => Err(e),
        }
    }

    /// Same, plus a synchronous embedding pass for whatever the scan left
    /// unembedded (cancelled mid-embed); no-op without an embedder. Scan and
    /// backfill run under one scan lock so a queued worker job can never
    /// interleave between them.
    pub fn index_folder_blocking_full(&self, path: &str, on_progress: &(dyn Fn(&IndexProgress) + Sync)) -> Result<i64> {
        self.wait_ready();
        let worker = self.detached_worker();
        let _scan = self.scan.lock();
        let id = self.ensure_folder(path)?;
        let registered = self.catalog.lock().folder_path(id)?.ok_or_else(|| anyhow!("folder vanished"))?;
        worker.scan_folders(&[(id, registered)], Some(on_progress))?;
        let result = if self.cancel.load(Ordering::Relaxed) {
            Err(Cancelled.into())
        } else {
            worker.backfill_embeddings(Some(on_progress))
        };
        drop(_scan);
        worker.notify_embedding_changes();
        worker.settle(&result, None);
        if result.is_err() {
            on_progress(&self.progress());
        }
        result?;
        Ok(id)
    }

    /// A worker sharing this engine's state, for synchronous callers.
    fn detached_worker(&self) -> Worker {
        Worker {
            catalog: self.catalog.clone(),
            index: self.index.clone(),
            extractor: self.extractor.clone(),
            embedder: self.embedder.clone(),
            vectors: self.vectors.clone(),
            progress: self.progress.clone(),
            scan: self.scan.clone(),
            cancel: self.cancel.clone(),
            catalog_path: self.catalog_path.clone(),
            scratch_dir: self.scratch_dir.clone(),
            on_progress: Arc::new(|_| {}),
            on_changed: Arc::new(|_| {}),
            embedding_changed: AtomicBool::new(false),
        }
    }
}

struct Worker {
    catalog: Arc<Mutex<Catalog>>,
    index: Arc<SearchIndex>,
    extractor: Arc<Extractor>,
    embedder: Option<Arc<Embedder>>,
    vectors: Arc<VectorIndex>,
    progress: Arc<Mutex<IndexProgress>>,
    cancel: Arc<AtomicBool>,
    scan: Arc<Mutex<()>>,
    catalog_path: PathBuf,
    scratch_dir: PathBuf,
    on_progress: ProgressSink,
    on_changed: ChangedSink,
    embedding_changed: AtomicBool,
}

impl Worker {
    fn run(self, receiver: Receiver<Job>, rebuild: bool, ready: &Ready) {
        if rebuild {
            // Not cancellable (a half-rebuilt index would not be rebuilt
            // again); a cancel request stops the start-up scan below instead.
            let result = {
                let _scan = self.scan.lock();
                self.rebuild_index()
            };
            self.settle(&result, None);
        }
        // Index everything once at start-up (picks up changes made while closed).
        // The scan lock makes the start-up job indivisible against a
        // synchronous `index_folder_blocking` started by a caller that did
        // not wait for `ready`.
        let result = self.run_job(Job::Live);
        let flagged = self.settle(&result, Some(&receiver));
        // A cancelled or failed start-up scan must not spawn an embedding
        // run: `handle` reports `Cancelled` and the pending files wait for
        // the next scan, exactly like the post-job rule below. `flagged`
        // catches a cancel that landed after the last file finished.
        if result.is_ok() && !flagged {
            // Files missing embeddings (upgrade migration, or an embed cancelled
            // earlier) finish before `ready`: headless callers then see the full
            // index AND vectors. The UI does not gate on `ready`; the phase is
            // shown in the panel meanwhile.
            let result = self.run_backfill();
            self.settle(&result, Some(&receiver));
            let _ = self.run_job(Job::SyncAll);
            self.auto_publish_publishers();
        }
        ready.set();
        while let Ok(job) = receiver.recv() {
            // An explicit backfill or sync/publish needs no follow-up backfill.
            let skip_followup = matches!(job, Job::Embed | Job::Sync(_) | Job::SyncAll | Job::Publish(_));
            let result = self.run_job(job);
            let flagged = self.settle(&result, Some(&receiver));
            // Successful scans may still leave unembedded files (embed was
            // skipped mid-run); finish them in the background. A cancelled
            // job leaves the rest for the next run — no background churn
            // right after "İptal".
            if result.is_ok() && !flagged && !skip_followup {
                let result = self.run_backfill();
                let bf_flagged = self.settle(&result, Some(&receiver));
                if result.is_ok() && !bf_flagged {
                    self.auto_publish_publishers();
                }
            }
        }
    }

    /// Closes a run: one that stopped early (cancel, or an error) is moved
    /// to idle, and after a cancel the queued jobs are dropped — except
    /// purges, which run now. The cancel flag is cleared under the progress
    /// lock, the same lock `Engine::cancel_indexing` sets it under, so a
    /// request can never leak into the next run.
    fn settle(&self, result: &Result<()>, receiver: Option<&Receiver<Job>>) -> bool {
        // Counted before the progress lock (never catalog inside progress).
        let pending = self.pending_embed();
        let (flagged, snapshot) = {
            let mut progress = self.progress.lock();
            let flagged = self.cancel.swap(false, Ordering::SeqCst);
            let stopped_early = progress.phase != IndexPhase::Idle;
            if stopped_early {
                progress.phase = IndexPhase::Idle;
                progress.current = None;
                progress.clear_embedding();
                progress.finished_at = Some(now());
                progress.cancelled = flagged || result.as_ref().is_err_and(is_cancelled);
            }
            if progress.phase == IndexPhase::Idle {
                progress.pending_embed = pending;
            }
            let changed = stopped_early || progress.cancelling;
            progress.cancelling = false;
            (flagged, changed.then(|| progress.clone()))
        };
        if let Some(snapshot) = snapshot {
            (self.on_progress)(&snapshot);
        }
        if flagged {
            if let Some(receiver) = receiver {
                let mut resume = false;
                let mut imported: Vec<i64> = Vec::new();
                let purges: Vec<i64> = receiver
                    .try_iter()
                    .filter_map(|job| match job {
                        Job::Purge(id) => Some(id),
                        Job::Resume => {
                            resume = true;
                            None
                        }
                        Job::Imported(ids) => {
                            imported.extend(ids);
                            None
                        }
                        _ => None,
                    })
                    .collect();
                for id in purges {
                    let _scan = self.scan.lock();
                    let _ = self.purge(id);
                }
                if resume || !imported.is_empty() {
                    // The removal or pack import that cancelled this run
                    // asked for the other folders to carry on: scan them now
                    // (live folders include an imported one).
                    let job = if resume { Job::Live } else { Job::Imported(imported) };
                    let result = self.run_job(job);
                    let flagged = self.settle(&result, Some(receiver));
                    if result.is_ok() && !flagged {
                        let result = self.run_backfill();
                        return self.settle(&result, Some(receiver));
                    }
                    return flagged;
                }
            }
        }
        flagged
    }

    fn run_job(&self, job: Job) -> Result<()> {
        let result = {
            let _scan = self.scan.lock();
            self.handle(job)
        };
        self.notify_embedding_changes();
        result
    }

    fn run_backfill(&self) -> Result<()> {
        let result = {
            let _scan = self.scan.lock();
            self.backfill_embeddings(None)
        };
        // Also notify files completed before a cancellation/error.
        self.notify_embedding_changes();
        result
    }

    fn notify_embedding_changes(&self) {
        if self.embedding_changed.swap(false, Ordering::SeqCst) {
            let count = self.catalog.lock().document_count();
            if let Ok(count) = count {
                (self.on_changed)(count);
            }
        }
    }

    fn commit_index(&self, writer: &mut tantivy::IndexWriter) -> Result<()> {
        let generation = self.catalog.lock().index_generation()?;
        writer.commit()?;
        self.index.reload()?;
        self.catalog.lock().mark_index_committed(generation)?;
        Ok(())
    }

    fn handle(&self, job: Job) -> Result<()> {
        // A previous failed commit must be repaired before a later no-op
        // scan can acknowledge its generation as if its pages were present.
        if self.catalog.lock().index_dirty()? {
            self.rebuild_index()?;
        }
        match job {
            Job::All => {
                let folders = self.catalog.lock().folder_ids()?;
                let mut scan_list = Vec::new();
                let mut sync_list = Vec::new();
                for (id, path) in folders {
                    if self.catalog.lock().folder_sync(id)?.is_some_and(|(m, _, _)| m == FolderSyncMode::Subscriber) {
                        sync_list.push(id);
                    } else {
                        scan_list.push((id, path));
                    }
                }
                for id in sync_list {
                    let _ = self.sync_subscriber(id);
                }
                self.scan_folders(&scan_list, None)
            }
            Job::Live | Job::Resume => {
                let folders = self.catalog.lock().live_folder_ids()?;
                self.scan_folders(&folders, None)
            }
            Job::Folder(id) => {
                if self.catalog.lock().folder_sync(id)?.is_some_and(|(m, _, _)| m == FolderSyncMode::Subscriber) {
                    let _ = self.sync_subscriber(id)?;
                    return Ok(());
                }
                let Some(path) = self.catalog.lock().folder_path(id)? else { return Ok(()) };
                self.scan_folders(&[(id, path)], None)
            }
            Job::Sync(id) => {
                let _ = self.sync_subscriber(id)?;
                Ok(())
            }
            Job::SyncAll => {
                let subscribers = self.catalog.lock().subscriber_folder_ids()?;
                for (id, _) in subscribers {
                    let _ = self.sync_subscriber(id);
                }
                Ok(())
            }
            Job::Publish(id) => {
                let _ = self.publish_sync(id, env!("CARGO_PKG_VERSION"))?;
                Ok(())
            }
            Job::Imported(ids) => {
                let mut folders = Vec::new();
                for id in ids {
                    if let Some(path) = self.catalog.lock().folder_path(id)? {
                        folders.push((id, path));
                    }
                }
                self.scan_folders(&folders, None)
            }
            Job::Paths(paths) => self.update_paths(paths),
            Job::Purge(id) => self.purge(id),
            Job::Embed => self.backfill_embeddings(None),
            #[cfg(test)]
            Job::Barrier(done) => {
                let _ = done.send(());
                Ok(())
            }
        }
    }

    /// Files whose text is read but whose semantic index is pending; `None`
    /// when no model is in use (configured but failed to load, or absent).
    fn pending_embed(&self) -> Option<usize> {
        self.embedder.as_ref().filter(|e| !e.failed())?;
        self.catalog.lock().unembedded_count().ok()
    }

    fn folder_kinds(&self, folder_id: i64) -> Result<Vec<FileKind>> {
        Ok(self.catalog.lock().folder_kinds(folder_id)?.unwrap_or_default())
    }

    /// Drops the records (indexed and failed) of kinds the folder no longer
    /// selects, from the catalog and the index, and commits.
    fn purge(&self, folder_id: i64) -> Result<()> {
        if self.catalog.lock().index_dirty()? {
            self.rebuild_index()?;
        }
        let dropped = {
            let catalog = self.catalog.lock();
            let Some(kinds) = catalog.folder_kinds(folder_id)? else { return Ok(()) };
            catalog.paths_outside_kinds(folder_id, &kinds)?
        };
        if dropped.is_empty() {
            return Ok(());
        }
        let mut writer = self.index.writer()?;
        for path in &dropped {
            self.index.delete_path(&writer, path);
            self.vectors.remove(path);
            self.catalog.lock().forget(path)?;
        }
        self.catalog.lock().adjust_file_count(folder_id, -(dropped.len() as i64))?;
        self.commit_index(&mut writer)?;
        let count = self.catalog.lock().document_count()?;
        (self.on_changed)(count);
        Ok(())
    }

    fn emit(&self, update: impl FnOnce(&mut IndexProgress), extra: Observer) {
        let mut snapshot = {
            let mut progress = self.progress.lock();
            update(&mut progress);
            if progress.phase != IndexPhase::Embedding {
                progress.clear_embedding();
            }
            if progress.phase != IndexPhase::Idle {
                progress.pending_embed = None;
            }
            progress.clone()
        };
        if snapshot.phase == IndexPhase::Idle {
            // A run just ended: say how many files still wait for their
            // semantic index (catalog read outside the progress lock).
            let pending = self.pending_embed();
            let mut progress = self.progress.lock();
            if progress.phase == IndexPhase::Idle {
                progress.pending_embed = pending;
            }
            snapshot.pending_embed = pending;
        }
        (self.on_progress)(&snapshot);
        if let Some(callback) = extra {
            callback(&snapshot);
        }
    }

    /// Replaces the complete index from authoritative stored page text (no
    /// extraction or OCR), after a schema change, loss, or interrupted batch.
    /// The document properties the catalog holds for `path`. Files
    /// catalogued before they were kept, or imported from a pack, have them
    /// read once from the file here; a file that is not reachable now stays
    /// unread and is tried on the next rebuild.
    fn stored_meta(&self, path: &str, kind: FileKind) -> DocMeta {
        if let Ok(Some(meta)) = self.catalog.lock().meta(path) {
            return meta;
        }
        if !matches!(kind, FileKind::Pdf | FileKind::Word | FileKind::Excel | FileKind::Presentation) {
            return DocMeta::default();
        }
        let file = Path::new(path);
        if !file.is_file() {
            return DocMeta::default();
        }
        let meta = self.extractor.read_meta(kind, file);
        let _ = self.catalog.lock().set_meta(path, &meta);
        meta
    }

    fn rebuild_index(&self) -> Result<()> {
        self.catalog.lock().invalidate_index()?;
        let paths = self.catalog.lock().indexed_paths()?;
        self.emit(
            |p| {
                *p = IndexProgress {
                    total: paths.len(),
                    // A cancel requested during the rebuild is honoured by
                    // the start-up scan that follows.
                    cancelling: p.cancelling,
                    ..IndexProgress::start(IndexPhase::Indexing, p.watching)
                }
            },
            None,
        );
        let mut writer = self.index.writer()?;
        writer.delete_all_documents()?;
        let mut last = Instant::now() - Duration::from_secs(1);
        for (done, path) in paths.iter().enumerate() {
            let (record, pages) = {
                let catalog = self.catalog.lock();
                (catalog.file(path)?, catalog.pages(path)?)
            };
            if let Some(record) = record {
                let mut document = ExtractedDocument::new(record.kind, pages);
                document.meta = self.stored_meta(path, record.kind);
                self.index.add(&writer, path, record.modified, &document)?;
            }
            if last.elapsed() >= Duration::from_millis(200) || done + 1 == paths.len() {
                last = Instant::now();
                self.emit(
                    |p| {
                        p.done = done + 1;
                        p.text_done = done + 1;
                        p.current = Some(path.clone());
                    },
                    None,
                );
            }
        }
        self.emit(|p| p.phase = IndexPhase::Committing, None);
        self.commit_index(&mut writer)?;
        let count = self.catalog.lock().document_count()?;
        (self.on_changed)(count);
        self.emit(
            |p| {
                p.phase = IndexPhase::Idle;
                p.current = None;
                p.finished_at = Some(now());
            },
            None,
        );
        Ok(())
    }
    fn scan_folders(&self, folders: &[(i64, String)], extra: Observer) -> Result<()> {
        if self.catalog.lock().index_dirty()? {
            self.rebuild_index()?;
        }
        if folders.is_empty() {
            return Ok(());
        }
        self.emit(
            |p| *p = IndexProgress { cancelling: p.cancelling, ..IndexProgress::start(IndexPhase::Scanning, p.watching) },
            extra,
        );
        let mut work = Vec::new();
        let mut vanished = Vec::new();
        for (folder_id, folder) in folders {
            self.purge(*folder_id)?;
            // A missing root keeps its records. Permission/IO failures keep
            // them too, but unlike absence are reported as traversal errors.
            match std::fs::metadata(folder) {
                Ok(meta) if meta.is_dir() => {},
                Ok(_) => continue,
                Err(error) if is_absent(&error) => continue,
                Err(error) => {
                    self.catalog.lock().replace_scan_errors(*folder_id, folder,
                        &[(folder.clone(), error.to_string())], now())?;
                    continue;
                }
            }
            let kinds = self.folder_kinds(*folder_id)?;
            let present = self.collect_dir(*folder_id, Path::new(folder), &kinds, &mut work, extra)?;
            let catalog = self.catalog.lock();
            for known in catalog.file_paths(*folder_id)? {
                if !present.contains(&known) {
                    vanished.push(known);
                }
            }
            catalog.finish_scan(*folder_id, present.len() as i64, now())?;
        }
        self.process(work, vanished, extra)
    }

    /// Check exact mtime precision. A legacy second-only row with a known
    /// matching byte hash adopts the fraction without replacing cached pages
    /// or embeddings. A mismatch returns the hash for the work item so the
    /// extraction path does not read the file twice just for hashing.
    fn current_file(&self, path: &Path, size: i64, modified: i64, fraction: u32) -> Result<(bool, Option<String>)> {
        let key = path_key(path);
        let language = self.extractor.ocr_language();
        let legacy = {
            let catalog = self.catalog.lock();
            if catalog.is_current(&key, size, modified, fraction, &language)? {
                return Ok((true, None));
            }
            catalog.legacy_content_hash(&key, size, modified, &language)?
        };
        if let Some(legacy) = legacy {
            {
                match hash_candidate(path, size, &self.cancel) {
                    Ok(Some(hash)) => {
                        let current = hash == legacy && self.catalog.lock()
                            .adopt_subsecond_mtime(&key, size, modified, fraction, &hash, &language)?;
                        return Ok((current, Some(hash)));
                    }
                    Err(error) if is_cancelled(&error) => return Err(error),
                    Ok(None) | Err(_) => {}, // extraction reports an unreadable file normally
                }
            }
        }
        Ok((false, None))
    }

    /// An incomplete traversal preserves known records beneath each failed
    /// path. Successfully visited siblings can still be indexed/deleted.
    fn collect_dir(
        &self,
        folder_id: i64,
        dir: &Path,
        kinds: &[FileKind],
        work: &mut Vec<WorkItem>,
        extra: Observer,
    ) -> Result<HashSet<String>> {
        let mut present = HashSet::new();
        let mut errors = Vec::new();
        let mut last_report = Instant::now();
        let mut walker = walkdir::WalkDir::new(dir).follow_links(false).into_iter();
        while let Some(entry) = walker.next() {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(Cancelled.into());
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    errors.push((path_key(error.path().unwrap_or(dir)), error.to_string()));
                    continue;
                }
            };
            let path = entry.path();
            if entry.depth() > 0 && entry.path_is_symlink() {
                // Junctions are links too (see `is_link`): prune before
                // descent, not after a leaf has escaped the root.
                walker.skip_current_dir();
                continue;
            }
            if entry.file_type().is_dir() {
                if entry.depth() > 0 && entry.file_name() == crate::sync::SHARED_INDEX_DIR {
                    walker.skip_current_dir();
                    continue;
                }
                if last_report.elapsed() >= Duration::from_millis(250) {
                    last_report = Instant::now();
                    self.emit(|p| if p.phase == IndexPhase::Scanning { p.current = Some(path_key(path)) }, extra);
                }
                continue;
            }
            if !entry.file_type().is_file() || !is_selected(path, kinds) || is_temporary(path) {
                continue;
            }
            // The listing already carries size and times: on Windows the
            // directory read returns them (no request per file — each one
            // was a full round trip on a network share); elsewhere this is
            // the same `symlink_metadata` as before.
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(error) => {
                    errors.push((path_key(path), error.to_string()));
                    continue;
                }
            };
            let (size, modified, fraction) = match file_times(&meta) {
                Ok(stamp) => stamp,
                Err(error) => {
                    errors.push((path_key(path), error.to_string()));
                    continue;
                }
            };
            let key = path_key(path);
            present.insert(key);
            let (current, hash) = self.current_file(path, size, modified, fraction)?;
            if !current {
                work.push((folder_id, path.to_path_buf(), size, modified, fraction, hash));
            }
            let queued = work.len();
            let mut progress = self.progress.lock();
            if progress.phase == IndexPhase::Scanning {
                progress.found += 1;
                progress.queued = queued;
            }
        }
        let catalog = self.catalog.lock();
        if !errors.is_empty() {
            let uncertain: Vec<String> = errors.iter().map(|(path, _)| normalize_folder(path)).collect();
            for known in catalog.paths_under(folder_id, &path_key(dir))? {
                let key = normalize_folder(&known);
                if uncertain.iter().any(|scope| key.starts_with(scope)) {
                    present.insert(known);
                }
            }
        }
        catalog.replace_scan_errors(folder_id, &path_key(dir), &errors, now())?;
        Ok(present)
    }

    /// Watcher events obey the full-scan no-child-link policy, including
    /// ancestor reparse points and vanished leaves. Only NotFound/ENOTDIR
    /// confirms absence; all other IO failures preserve searchable records.
    fn update_paths(&self, paths: Vec<PathBuf>) -> Result<()> {
        let mut work = Vec::new();
        let mut vanished = Vec::new();
        let mut roots_touched = false;
        let roots = self.catalog.lock().folder_ids()?;
        for path in paths {
            let key = path_key(&path);
            let normalized = normalize_folder(&key);
            if roots.iter().any(|(_, root)| {
                let root = normalize_folder(root);
                root == normalized || is_within(&root, &normalized)
            }) {
                roots_touched = true;
                continue;
            }
            let Some((folder_id, root)) = self.catalog.lock().folder_for(&key)? else { continue };
            match std::fs::metadata(&root) {
                Ok(meta) if meta.is_dir() => {},
                Ok(_) => { roots_touched = true; continue; },
                Err(error) if is_absent(&error) => { roots_touched = true; continue; },
                Err(error) => {
                    self.catalog.lock().replace_scan_errors(folder_id, &root,
                        &[(root.clone(), error.to_string())], now())?;
                    roots_touched = true;
                    continue;
                }
            }
            match allowed_child_path(Path::new(&root), &path) {
                Ok(true) => {},
                Ok(false) => {
                    vanished.extend(self.catalog.lock().paths_under(folder_id, &key)?);
                    continue;
                }
                Err(error) => {
                    self.catalog.lock().replace_scan_errors(folder_id, &key,
                        &[(key.clone(), error.to_string())], now())?;
                    roots_touched = true;
                    continue;
                }
            }
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => {
                    let kinds = self.folder_kinds(folder_id)?;
                    let present = self.collect_dir(folder_id, &path, &kinds, &mut work, None)?;
                    for known in self.catalog.lock().paths_under(folder_id, &key)? {
                        if !present.contains(&known) {
                            vanished.push(known);
                        }
                    }
                }
                Ok(meta) if meta.is_file() => {
                    // This path may have been a directory, or the old
                    // casing of the same NTFS file. Drop those identities
                    // even if the replacement kind is not selected.
                    for known in self.catalog.lock().paths_under(folder_id, &key)? {
                        if known != key {
                            vanished.push(known);
                        }
                    }
                    if !is_selected(&path, &self.folder_kinds(folder_id)?) || is_temporary(&path) {
                        continue;
                    }
                    match file_times(&meta) {
                        Ok((size, modified, fraction)) => {
                            let (current, hash) = self.current_file(&path, size, modified, fraction)?;
                            if !current {
                                work.push((folder_id, path, size, modified, fraction, hash));
                            }
                            self.catalog.lock().replace_scan_errors(folder_id, &key, &[], now())?;
                        }
                        Err(error) => {
                            self.catalog.lock().replace_scan_errors(folder_id, &key,
                                &[(key.clone(), error.to_string())], now())?;
                            roots_touched = true;
                        }
                    }
                }
                Ok(_) => vanished.extend(self.catalog.lock().paths_under(folder_id, &key)?),
                Err(error) if is_absent(&error) => {
                    // The event can be the old casing of a renamed file on
                    // Windows, so re-check each known identity before drop.
                    let known_paths = self.catalog.lock().paths_under(folder_id, &key)?;
                    for known in known_paths {
                        match std::fs::symlink_metadata(&known) {
                            Err(error) if is_absent(&error) => vanished.push(known),
                            Err(error) => {
                                self.catalog.lock().replace_scan_errors(folder_id, &known,
                                    &[(known.clone(), error.to_string())], now())?;
                                roots_touched = true;
                            }
                            Ok(_) => {},
                        }
                    }
                }
                Err(error) => {
                    self.catalog.lock().replace_scan_errors(folder_id, &key,
                        &[(key.clone(), error.to_string())], now())?;
                    roots_touched = true;
                }
            }
        }
        // On Windows, differently cased watcher spellings address one file.
        // Canonicalize existing paths before dedup so that they cannot race
        // two stores and resurrect both spellings in one batch.
        #[cfg(windows)]
        for item in &mut work {
            if let Ok(actual) = std::fs::canonicalize(&item.1) {
                let actual = PathBuf::from(path_key(&actual));
                if actual != item.1 {
                    vanished.extend(self.catalog.lock().paths_under(item.0, &path_key(&item.1))?
                        .into_iter().filter(|known| known != &path_key(&actual)));
                    item.1 = actual;
                }
            }
        }
        let mut seen = HashSet::new();
        work.retain(|item| seen.insert(path_key(&item.1)));
        // A path queued for store must never be deleted as an old spelling.
        vanished.retain(|path| !seen.contains(path));
        vanished.sort();
        vanished.dedup();
        {
            let catalog = self.catalog.lock();
            let mut deltas: HashMap<i64, i64> = HashMap::new();
            for (folder_id, path, _, _, _, _) in &work {
                if !catalog.knows(&path_key(path))? {
                    *deltas.entry(*folder_id).or_default() += 1;
                }
            }
            for known in &vanished {
                if let Some((folder_id, _)) = catalog.folder_for(known)? {
                    *deltas.entry(folder_id).or_default() -= 1;
                }
            }
            for (folder_id, delta) in deltas {
                catalog.adjust_file_count(folder_id, delta)?;
            }
        }
        if work.is_empty() && vanished.is_empty() {
            if roots_touched {
                let count = self.catalog.lock().document_count()?;
                (self.on_changed)(count);
            }
            return Ok(());
        }
        self.emit(|p| *p = IndexProgress::start(IndexPhase::Indexing, p.watching), None);
        self.process(work, vanished, None)
    }

    fn process(
        &self,
        work: Vec<WorkItem>,
        vanished: Vec<String>,
        extra: Observer,
    ) -> Result<()> {
        let total = work.len();
        self.emit(|p| {
            p.phase = IndexPhase::Indexing;
            p.total = total;
        }, extra);
        let mut writer = self.index.writer()?;
        let throttle = Mutex::new(Instant::now() - Duration::from_secs(1));
        // Files since the last commit, and when that commit was.
        let since_commit = Mutex::new((0usize, None::<Instant>));
        let mutation_error = Mutex::new(None::<String>);
        let writer_lock = Mutex::new(&mut writer);
        let checked_folders = Mutex::new(HashSet::new());
        // Files a cancel kept from finishing (not started, or OCR killed).
        let skipped = std::sync::atomic::AtomicUsize::new(0);
        // Files on another computer (a share, a mapped drive) are copied
        // here once, hashed on the way, and read from the copy.
        let staging = Staging::for_run();
        // As many workers as OCR slots: the slots themselves (shared with
        // every page of every file) cap Tesseract processes at
        // max(1, cores - 1). Network files spend most of their time waiting
        // for the share, so a few more workers keep it busy meanwhile; the
        // OCR slots still bound the CPU work.
        let remote = work.iter().any(|item| is_remote(&item.1));
        let workers = if remote { (self.extractor.ocr_jobs() + NETWORK_EXTRA_WORKERS).min(MAX_WORKERS) } else { self.extractor.ocr_jobs() };
        let pool = rayon::ThreadPoolBuilder::new().num_threads(workers).build()?;
        pool.install(|| {
            work.into_par_iter().for_each(|(folder_id, path, size, modified, modified_subsec, known_hash)| {
                if self.cancel.load(Ordering::Relaxed) {
                    skipped.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                let key = path_key(&path);
                let Some(root) = self.catalog.lock().folder_path(folder_id).ok().flatten() else { return };
                match allowed_child_path_cached(Path::new(&root), &path, Some(&checked_folders)) {
                    Ok(true) => {},
                    Ok(false) => return,
                    Err(error) => {
                        let _ = self.catalog.lock().replace_scan_errors(folder_id, &key,
                            &[(key.clone(), error.to_string())], now());
                        return;
                    }
                }
                // Text/log limits are knowable from metadata. Never stream
                // gigabytes only to have extraction reject them afterwards.
                let oversized_text = oversized_text(&path, size);
                // One read of the file: the hash (for copies/moves) and, for
                // a network file, the local copy that extraction reads —
                // PDF and Office readers jump around inside a file, and each
                // jump over the network was another round trip. A dropped
                // share or a file held open elsewhere is tried again.
                let read = with_retries(&self.cancel, || match staging.as_ref() {
                    Some(staging) if is_remote(&path) && within_hash_limit(&path, size) => {
                        staging.copy(&path, &self.cancel).map(|(staged, hash)| (Some(hash), Some(staged)))
                    }
                    _ => match &known_hash {
                        Some(hash) => Ok((Some(hash.clone()), None)),
                        None => hash_candidate(&path, size, &self.cancel).map(|hash| (hash, None)),
                    },
                });
                if read.as_ref().is_err_and(is_cancelled) {
                    skipped.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                // A file that stayed unreachable is recorded with that
                // error (it is retried on the next scan); any other read
                // error is left to extraction, which reports it normally.
                let unreachable = read.as_ref().err().filter(|error| transient_error(error).is_some()).map(|error| format!("{error:#}"));
                let (content_hash, staged) = read.unwrap_or((None, None));
                let reuse = if unreachable.is_some() { None } else { self.reusable(&path, &key, content_hash.as_deref()) };
                // `copied` = a fully read identical file donated its pages;
                // its chunk vectors are copied inside `store` too.
                let (result, copied) = match reuse {
                    Some((document, source)) => (Ok(document), Some(source)),
                    None if unreachable.is_some() => (Err(anyhow!(unreachable.clone().unwrap_or_default())), None),
                    None if oversized_text => (Err(anyhow!("Text file too large (maximum {MAX_TEXT_FILE_BYTES} bytes)")), None),
                    None => match &staged {
                        Some(staged) => (staged.extract(&self.extractor, &path, &self.cancel), None),
                        None => (self.extractor.extract_cancellable(&path, &self.cancel), None),
                    },
                };
                drop(staged);
                // A half-read file is neither indexed nor recorded as failed:
                // it is simply not current, so the next scan picks it up.
                if result.as_ref().is_err_and(is_cancelled) {
                    skipped.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                let mut failed = result.is_err();
                {
                    let snapshot = {
                        let mut progress = self.progress.lock();
                        progress.text_done += 1;
                        progress.clone()
                    };
                    let mut last = throttle.lock();
                    if last.elapsed() >= Duration::from_millis(200) || snapshot.text_done == snapshot.total {
                        *last = Instant::now();
                        (self.on_progress)(&snapshot);
                        if let Some(callback) = extra {
                            callback(&snapshot);
                        }
                    }
                }
                match result {
                    Ok(document) => {
                        // The semantic index is built after the scan, by the
                        // backfill pass (embedded=0 marks the file for it):
                        // a scan only reads text. Embedding inline held each
                        // worker on the model for seconds per file, so on an
                        // office PC the share and Tesseract sat idle and
                        // keyword search waited for the slowest stage. A copy
                        // of an embedded file brings its vectors along.
                        let has_text = document.pages.iter().any(|p| !p.is_failed() && !p.text.trim().is_empty());
                        let copy_from = copied
                            .as_ref()
                            .and_then(|(source, source_embedded)| source_embedded.then_some(source.as_str()));
                        let embedded = copy_from.is_some() || !has_text;
                        let stats = page_stats(&document, LOW_CONFIDENCE_FLOOR);
                        let record = FileRecord {
                            path: key.clone(),
                            folder_id: folder_id,
                            kind: document.kind,
                            size: size,
                            modified: modified,
                            modified_subsec: Some(modified_subsec),
                            page_count: stats.pages as i64,
                            ocr_pages: stats.ocr as i64,
                            low_confidence_pages: stats.low_confidence as i64,
                            failed_pages: stats.failed as i64,
                            content_hash,
                            ocr_language: document.ocr_language.clone(),
                        };
                        // `store` re-checks the donor's content hash inside
                        // its transaction; on a refusal the file is stored
                        // unembedded and the backfill embeds it.
                        // The catalog lock covers the catalog write only: the
                        // guard used to live through the whole expression, so
                        // a search waited for the Tantivy add too (163 ms on a
                        // 3 MB text file). The writer lock still
                        // keeps store + add together against other workers.
                        let stored = {
                            let writer = writer_lock.lock();
                            // One guard for both writes: a second `lock()` in
                            // the same expression would wait on the first.
                            let cloned = {
                                let mut catalog = self.catalog.lock();
                                catalog
                                    .store(&record, &document.pages, &[], copy_from, embedded, now())
                                    .and_then(|cloned| catalog.set_meta(&key, &document.meta).map(|()| cloned))
                            };
                            let stored = cloned.and_then(|cloned| self.index.add(&writer, &key, modified, &document).map(|()| cloned));
                            if let Err(error) = &stored {
                                self.index.delete_path(&writer, &key);
                                if let Err(error) = self.catalog.lock().record_failure(
                                    folder_id, &key, size, modified, modified_subsec, &format!("{error:#}"), now(),
                                ) {
                                    *mutation_error.lock() = Some(format!("{error:#}"));
                                }
                            }
                            stored
                        };
                        match stored {
                            Err(_) => {
                                // Recorded as a failure under the writer
                                // guard above.
                                failed = true;
                                self.vectors.remove(&key);
                            }
                            Ok(cloned) => {
                                let file_chunks = if cloned { self.catalog.lock().chunks(&key).unwrap_or_default() } else { Vec::new() };
                                self.vectors.set(&key, document.kind, modified, &file_chunks);
                            }
                        }
                    }
                    Err(error) => {
                        let writer = writer_lock.lock();
                        self.index.delete_path(&writer, &key);
                        self.vectors.remove(&key);
                        if let Err(error) = self.catalog.lock().record_failure(
                            folder_id, &key, size, modified, modified_subsec, &format!("{error:#}"), now(),
                        ) {
                            *mutation_error.lock() = Some(format!("{error:#}"));
                        }
                    }
                }
                let commit_now = {
                    let mut state = since_commit.lock();
                    state.0 += 1;
                    let due = state.0 >= COMMIT_EVERY && state.1.is_none_or(|last| last.elapsed() >= COMMIT_GAP);
                    if due {
                        *state = (0, Some(Instant::now()));
                    }
                    due
                };
                if commit_now {
                    let mut writer = writer_lock.lock();
                    if mutation_error.lock().is_none() && self.commit_index(&mut writer).is_ok() {
                        let count = self.catalog.lock().document_count();
                        if let Ok(count) = count {
                            (self.on_changed)(count);
                        }
                    }
                }
                let mut last = throttle.lock();
                let snapshot = {
                    let mut progress = self.progress.lock();
                    progress.done += 1;
                    progress.failed += failed as usize;
                    progress.current = Some(key);
                    progress.clone()
                };
                if last.elapsed() >= Duration::from_millis(200) || snapshot.done == snapshot.total {
                    *last = Instant::now();
                    (self.on_progress)(&snapshot);
                    if let Some(callback) = extra {
                        callback(&snapshot);
                    }
                }
            });
        });
        drop(writer_lock);
        // Never acknowledge or commit a batch whose catalog counterpart
        // failed. Dropping the writer rolls back its uncommitted mutations;
        // committed SQLite rows remain dirty and reconcile on the next job.
        if let Some(error) = mutation_error.into_inner() {
            return Err(anyhow!(error));
        }
        let interrupted = skipped.into_inner() > 0;
        // Vanished paths go last: a moved/copied file above could still
        // reuse their stored pages instead of being OCR'd again. A cancelled
        // run leaves them for the rescan that finishes its work, so moved
        // files it did not reach can still reuse them.
        if !interrupted {
            for path in &vanished {
                self.index.delete_path(&writer, path);
                self.vectors.remove(path);
                self.catalog.lock().forget(path)?;
            }
        }
        self.emit(|p| p.phase = IndexPhase::Committing, extra);
        self.commit_index(&mut writer)?;
        let count = self.catalog.lock().document_count()?;
        (self.on_changed)(count);
        self.emit(
            |p| {
                p.phase = IndexPhase::Idle;
                p.current = None;
                p.finished_at = Some(now());
                p.cancelled = interrupted;
                p.unread = if interrupted { p.total.saturating_sub(p.done) } else { 0 };
            },
            extra,
        );
        if interrupted {
            // The run was cancelled: report it so callers (worker loop, eval
            // CLI, tests) skip follow-up work — most importantly the
            // embedding backfill, which must never start on a cancelled run.
            return Err(Cancelled.into());
        }
        Ok(())
    }
}

impl Worker {
    /// Best-effort auto-publish for every Publisher folder after a completed
    /// scan + embedding pass.
    fn auto_publish_publishers(&self) {
        let publishers = self.catalog.lock().publisher_folder_ids().unwrap_or_default();
        for (id, _) in publishers {
            let _scan = self.scan.lock();
            let _ = self.publish_sync(id, env!("CARGO_PKG_VERSION"));
        }
    }

    /// Publishes a folder's index into `<folder>/.zoria-index/` as either a
    /// full base pack (first publish, missing base, or delta compaction) or
    /// an incremental delta pack. Caller holds `self.scan`.
    fn publish_sync(&self, folder_id: i64, app_version: &str) -> Result<SyncReport> {
        let (root, kinds, file_count) = {
            let catalog = self.catalog.lock();
            let root = catalog
                .folder_path(folder_id)?
                .ok_or_else(|| EngineError::new("folder_missing", format!("No folder with id {folder_id}")))?;
            let kinds = catalog.folder_kinds(folder_id)?.unwrap_or_default();
            let count = catalog.file_paths(folder_id)?.len() as i64;
            (root, kinds, count)
        };
        let root_path = Path::new(&root);
        let dir = crate::sync::shared_dir(root_path);
        let existing = crate::sync::read_manifest(root_path).ok().flatten();
        let ocr_language = self.extractor.ocr_language();
        let meta = crate::pack::PackMeta {
            app_version,
            ocr_language: &ocr_language,
            vector_id: crate::embed::VECTOR_ID,
            extract_version: crate::catalog::EXTRACT_VERSION,
        };
        let (upserted_rels, deleted_rels) = self.catalog.lock().diff_sync_state(folder_id, &root, &kinds)?;
        let need_base = match &existing {
            None => true,
            Some(m) => {
                !dir.join(&m.base_file).is_file()
                    || m.deltas.len() >= crate::sync::COMPACT_AFTER_DELTAS
                    || m.vector_id != meta.vector_id
                    || m.ocr_language != meta.ocr_language
            }
        };
        if !need_base && upserted_rels.is_empty() && deleted_rels.is_empty() {
            let rev = existing.as_ref().map_or(0, |m| m.revision);
            return Ok(SyncReport {
                mode: FolderSyncMode::Publisher,
                revision: rev,
                upserted: 0,
                deleted: 0,
                compacted: false,
                up_to_date: true,
            });
        }
        let next_rev = existing.as_ref().map_or(1, |m| m.revision + 1);
        std::fs::create_dir_all(&dir)
            .map_err(|e| EngineError::new("pack_write", format!("{}: {e}", dir.display())))?;
        let (manifest, upserted_count, deleted_count, compacted) = if need_base {
            let base_name = crate::sync::base_file_name(next_rev);
            let info = crate::pack::write_pack(
                &self.catalog_path,
                &self.scratch_dir,
                folder_id,
                &root,
                &kinds,
                &meta,
                &dir.join(&base_name),
            )?;
            let manifest = crate::sync::new_base_manifest(next_rev, base_name, &root, info.file_count, &meta);
            (manifest, info.file_count as usize, 0, existing.is_some())
        } else {
            let mut manifest = existing.expect("checked above");
            let delta_name = crate::sync::delta_file_name(next_rev);
            let entry = crate::sync::write_delta_pack(
                &self.catalog_path,
                &self.scratch_dir,
                folder_id,
                &root,
                &kinds,
                &upserted_rels,
                &deleted_rels,
                &meta,
                &dir.join(&delta_name),
                next_rev,
            )?;
            let up = upserted_rels.len();
            let del = deleted_rels.len();
            manifest.revision = next_rev;
            manifest.updated_at = now();
            manifest.file_count = file_count;
            manifest.app_version = app_version.to_string();
            manifest.deltas.push(entry);
            (manifest, up, del, false)
        };
        crate::sync::write_manifest_atomic(&dir, &manifest)?;
        crate::sync::prune_old_files(&dir, &manifest);
        {
            let mut catalog = self.catalog.lock();
            catalog.snapshot_sync_state(folder_id, &root, &kinds)?;
            catalog.set_folder_sync_progress(folder_id, manifest.revision, now(), None)?;
        }
        Ok(SyncReport {
            mode: FolderSyncMode::Publisher,
            revision: manifest.revision,
            upserted: upserted_count,
            deleted: deleted_count,
            compacted,
            up_to_date: false,
        })
    }

    /// Pulls new base/delta packs from `<folder>/.zoria-index/` into a
    /// Subscriber folder without scanning or OCR'ing the share. Caller holds `self.scan`.
    fn sync_subscriber(&self, folder_id: i64) -> Result<SyncReport> {
        let (root, kinds, current_rev) = {
            let catalog = self.catalog.lock();
            let root = catalog
                .folder_path(folder_id)?
                .ok_or_else(|| EngineError::new("folder_missing", format!("No folder with id {folder_id}")))?;
            let kinds = catalog.folder_kinds(folder_id)?.unwrap_or_default();
            let rev = catalog.folder_sync(folder_id)?.map_or(0, |(_, r, _)| r);
            (root, kinds, rev)
        };
        let root_path = Path::new(&root);
        let Some(manifest) = crate::sync::read_manifest(root_path)? else {
            return Err(EngineError::new("pack_invalid", format!("No .zoria-index manifest in {root}")));
        };
        if current_rev >= manifest.revision {
            return Ok(SyncReport {
                mode: FolderSyncMode::Subscriber,
                revision: current_rev,
                upserted: 0,
                deleted: 0,
                compacted: false,
                up_to_date: true,
            });
        }
        let dir = crate::sync::shared_dir(root_path);
        let keep_vectors = manifest.vector_id == crate::embed::VECTOR_ID;
        let full_reset = current_rev == 0 || current_rev < manifest.base_revision;
        let mut total_upserted = 0usize;
        let mut total_deleted = 0usize;
        if full_reset {
            let base_path = dir.join(&manifest.base_file);
            let local_base = crate::pack::LocalPack::copy(&base_path, &self.scratch_dir)?;
            let removed = self.catalog.lock().clear_folder_records(folder_id)?;
            for path in &removed {
                self.vectors.remove(path);
            }
            let imported = self.catalog.lock().import_pack(folder_id, local_base.path(), &kinds, keep_vectors)?;
            total_upserted += imported.max(0) as usize;
            drop(local_base);
            for delta in manifest.deltas.iter().filter(|d| d.revision > manifest.base_revision) {
                let local_delta = crate::pack::LocalPack::copy(&dir.join(&delta.file), &self.scratch_dir)?;
                let (up, del) = self.catalog.lock().apply_delta_pack(folder_id, local_delta.path(), &kinds, keep_vectors)?;
                total_upserted += up.len();
                total_deleted += del.len();
            }
            if self.embedder.is_some() {
                let chunks = self.catalog.lock().folder_chunks(folder_id)?;
                let mut by_path: HashMap<String, (FileKind, i64, Vec<(usize, Vec<f32>)>)> = HashMap::new();
                for (path, kind, modified, page, vector) in chunks {
                    by_path.entry(path).or_insert((kind, modified, Vec::new())).2.push((page, vector));
                }
                for (path, (kind, modified, chunks)) in by_path {
                    self.vectors.set(&path, kind, modified, &chunks);
                }
            }
            self.rebuild_index()?;
        } else {
            let mut writer = self.index.writer()?;
            for delta in manifest.deltas.iter().filter(|d| d.revision > current_rev) {
                let local_delta = crate::pack::LocalPack::copy(&dir.join(&delta.file), &self.scratch_dir)?;
                let (upserted, deleted) =
                    self.catalog.lock().apply_delta_pack(folder_id, local_delta.path(), &kinds, keep_vectors)?;
                total_upserted += upserted.len();
                total_deleted += deleted.len();
                for path in &deleted {
                    self.index.delete_path(&writer, path);
                    self.vectors.remove(path);
                }
                for path in &upserted {
                    let (record, pages, meta, chunks) = {
                        let catalog = self.catalog.lock();
                        (
                            catalog.file(path)?,
                            catalog.pages(path)?,
                            catalog.meta(path)?,
                            if self.embedder.is_some() { catalog.chunks(path)? } else { Vec::new() },
                        )
                    };
                    if let Some(record) = record {
                        let mut document = ExtractedDocument::new(record.kind, pages);
                        document.meta = meta.unwrap_or_default();
                        self.index.add(&writer, path, record.modified, &document)?;
                        if self.embedder.is_some() {
                            self.vectors.set(path, record.kind, record.modified, &chunks);
                        }
                    }
                }
            }
            self.commit_index(&mut writer)?;
        }
        self.catalog
            .lock()
            .set_folder_sync_progress(folder_id, manifest.revision, now(), Some(manifest.updated_at))?;
        let count = self.catalog.lock().document_count()?;
        (self.on_changed)(count);
        Ok(SyncReport {
            mode: FolderSyncMode::Subscriber,
            revision: manifest.revision,
            upserted: total_upserted,
            deleted: total_deleted,
            compacted: full_reset,
            up_to_date: false,
        })
    }

    /// Stored pages of an identical, fully read file elsewhere in the
    /// catalog (copy, move, rename) — the expensive OCR is not repeated, and
    /// when that file is already embedded its chunk vectors are copied too.
    /// Donor lookup and the page read share one catalog lock, so a parallel
    /// worker re-storing the donor can never pair a new record with pages
    /// from another record. Returns the document plus `(source path, source
    /// was embedded)`; the chunk copy itself is re-verified inside `store`.
    fn reusable(&self, path: &Path, key: &str, content_hash: Option<&str>) -> Option<(ExtractedDocument, (String, bool))> {
        let kind = FileKind::from_path(path)?;
        let catalog = self.catalog.lock();
        let language = self.extractor.ocr_language();
        let (source, embedded) = catalog.reusable_source(content_hash?, kind, key, &language).ok()??;
        let pages = catalog.pages_with_words(&source).ok()?;
        let donor_meta = catalog.meta(&source).ok().flatten();
        drop(catalog);
        let mut document = ExtractedDocument::new(kind, pages);
        if document.ocr_pages() > 0 {
            document.ocr_language = Some(language);
        }
        // Identical bytes state identical properties.
        document.meta = donor_meta.unwrap_or_else(|| self.extractor.read_meta(kind, path));
        Some((document, (source, embedded)))
    }

    /// Fills chunk embeddings for catalogued files that lack them: files
    /// from before the model shipped (catalog migration keeps them at
    /// `embedded=0`), files whose embed was cancelled mid-run, and copies
    /// whose donor was not embedded yet. Runs after a job settles; a cancel
    /// stops between files — finished files keep their chunks.
    fn backfill_embeddings(&self, extra: Observer) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            // A cancel already landed: after "İptal" no new embedding run
            // starts — the pending files wait for the next scan/backfill.
            return Err(Cancelled.into());
        }
        let Some(embedder) = &self.embedder else { return Ok(()) };
        if !embedder.usable() {
            return Ok(());
        }
        let catalog = self.catalog.lock();
        let pending = catalog.unembedded_paths()?;
        drop(catalog);
        if pending.is_empty() {
            return Ok(());
        }
        self.emit(
            |p| {
                *p = IndexProgress {
                    total: pending.len(),
                    embed_total: pending.len(),
                    cancelling: p.cancelling,
                    ..IndexProgress::start(IndexPhase::Embedding, p.watching)
                }
            },
            extra,
        );
        for (done, path) in pending.iter().enumerate() {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(Cancelled.into());
            }
            self.emit(
                |p| {
                    p.current = Some(path.clone());
                    p.chunks_done = Some(0);
                    p.chunks_total = None;
                    p.embedding_elapsed_secs = Some(0);
                },
                extra,
            );
            let (record, pages) = {
                let catalog = self.catalog.lock();
                (catalog.file(path)?, catalog.pages(path)?)
            };
            let mut finished = false;
            if let Some(record) = record {
                let started = Instant::now();
                // An ONNX batch can take much longer than a second. The
                // scoped timer stops and joins on success, error or unwind;
                // no late event can overwrite the next file/phase.
                let vectors = with_heartbeat(
                    Duration::from_secs(1),
                    || {
                        embedder.embed_document_with_progress(
                            &document_title(path),
                            record.kind,
                            &pages,
                            &self.cancel,
                            &|chunks_done, chunks_total| {
                                self.emit(
                                    |p| {
                                        p.chunks_done = Some(chunks_done);
                                        p.chunks_total = Some(chunks_total);
                                        p.embedding_elapsed_secs = Some(started.elapsed().as_secs());
                                    },
                                    extra,
                                );
                            },
                        )
                    },
                    || self.emit(|p| p.embedding_elapsed_secs = Some(started.elapsed().as_secs()), extra),
                );
                // One failed embed stays pending for the next pass; it is
                // still a processed file in the existing done/total counter.
                match vectors {
                    Ok(vectors) => {
                        let chunk_refs: Vec<(usize, Vec<f32>)> =
                            vectors.iter().map(|c| (c.page, c.vector.clone())).collect();
                        self.catalog.lock().store_chunks(path, &chunk_refs)?;
                        self.vectors.set(path, record.kind, record.modified, &chunk_refs);
                        self.embedding_changed.store(true, Ordering::SeqCst);
                        finished = true;
                    }
                    Err(error) if is_cancelled(&error) => return Err(error),
                    Err(_) => {}
                }
            }
            self.emit(
                |p| {
                    p.done = done + 1;
                    p.embed_done += finished as usize;
                    p.clear_embedding();
                },
                extra,
            );
        }
        self.emit(
            |p| {
                p.phase = IndexPhase::Idle;
                p.current = None;
                p.finished_at = Some(now());
            },
            extra,
        );
        Ok(())
    }
}

/// Keeps progress alive even while one blocking model call is running.
/// Dropping the sender wakes the timer immediately; a scope also joins it
/// when `operation` unwinds, so it cannot outlive its file or worker.
fn with_heartbeat<T>(interval: Duration, operation: impl FnOnce() -> T, heartbeat: impl Fn() + Sync) -> T {
    std::thread::scope(|scope| {
        let (stop, receiver) = channel::<()>();
        let heartbeat = &heartbeat;
        scope.spawn(move || {
            while matches!(receiver.recv_timeout(interval), Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
                heartbeat();
            }
        });
        let result = operation();
        drop(stop);
        result
    })
}

fn oversized_text(path: &Path, size: i64) -> bool {
    matches!(FileKind::from_path(path), Some(FileKind::Text | FileKind::Log)) && size as u64 > MAX_TEXT_FILE_BYTES
}

fn hash_candidate(path: &Path, size: i64, cancel: &AtomicBool) -> Result<Option<String>> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Cancelled.into());
    }
    if !within_hash_limit(path, size) {
        return Ok(None);
    }
    content_hash(path, cancel).map(Some)
}

/// Extra file workers while a run reads from another computer.
const NETWORK_EXTRA_WORKERS: usize = 4;
const MAX_WORKERS: usize = 16;
/// Waits before the second and third try of a read that failed with a
/// passing error (a dropped share, a file held open elsewhere).
const RETRY_WAITS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(6)];

/// Whether a file of this size is hashed at all (see `hash_candidate`):
/// files over their kind's input limit are rejected unread.
fn within_hash_limit(path: &Path, size: i64) -> bool {
    let limit = match FileKind::from_path(path) {
        Some(FileKind::Text | FileKind::Log) => Some(MAX_TEXT_FILE_BYTES),
        Some(FileKind::Image) => Some(MAX_IMAGE_FILE_BYTES),
        Some(FileKind::Word | FileKind::Excel | FileKind::Presentation) => Some(MAX_OFFICE_FILE_BYTES),
        _ => None,
    };
    !limit.is_some_and(|limit| size >= 0 && size as u64 > limit)
}

/// A file on another computer: a UNC path (`\\sunucu\paylaşım\…`) or a
/// drive letter mapped to a network share.
#[cfg(windows)]
fn is_remote(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => drive_is_remote(letter),
            _ => false,
        },
        _ => false,
    }
}

#[cfg(windows)]
fn drive_is_remote(letter: u8) -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
    }
    const DRIVE_REMOTE: u32 = 4;
    let root: Vec<u16> = format!("{}:\\", letter as char).encode_utf16().chain(Some(0)).collect();
    // SAFETY: `root` is a NUL-terminated UTF-16 string that outlives the call.
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
}

#[cfg(not(windows))]
fn is_remote(_path: &Path) -> bool {
    // Tests stand a folder of this name in for a network share.
    #[cfg(test)]
    if _path.components().any(|part| part.as_os_str() == tests::NETWORK_SHARE_STAND_IN) {
        return true;
    }
    false
}

fn transient_error(error: &anyhow::Error) -> Option<&'static str> {
    error.chain().find_map(|cause| cause.downcast_ref::<std::io::Error>()?.raw_os_error()).and_then(crate::catalog::transient_code)
}

/// Runs `read` again after a passing error (see `transient_code`), up to
/// three tries; a cancel ends the wait at once.
fn with_retries<T>(cancel: &AtomicBool, mut read: impl FnMut() -> Result<T>) -> Result<T> {
    let mut waits = RETRY_WAITS.iter();
    loop {
        let result = read();
        let wait = match &result {
            Err(error) if transient_error(error).is_some() => waits.next(),
            _ => None,
        };
        let Some(wait) = wait else { return result };
        let until = Instant::now() + *wait;
        while Instant::now() < until {
            if cancel.load(Ordering::Relaxed) {
                return Err(Cancelled.into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The local folder where network files are copied for reading: one per
/// run, under a folder of this process, made on the first copy (a run
/// with no network files leaves nothing on disk). A copy only lives while
/// its file is read, so another process's folder that is a day old is
/// what a crashed run left there, and is removed. Runs of this process
/// never touch each other's folder: two can index at once.
struct Staging {
    dir: PathBuf,
    next: std::sync::atomic::AtomicU64,
}

impl Staging {
    fn root() -> PathBuf {
        std::env::temp_dir().join("zoria-arsiv-okuma")
    }

    /// `None` if no local folder can be made: files are then read in
    /// place, as before.
    fn for_run() -> Option<Self> {
        static RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = Self::root();
        let own = format!("{}", std::process::id());
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                // Another process's folder is only taken once it is stale
                // (a second instance may be reading right now).
                let stale = entry.metadata().and_then(|m| m.modified()).ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|age| age > Duration::from_secs(24 * 3600));
                if entry.file_name().to_string_lossy() != own && stale {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
        // Checked now so a run whose copies cannot be made reads in place.
        std::fs::create_dir_all(&root).ok()?;
        let dir = root.join(own).join(RUNS.fetch_add(1, Ordering::Relaxed).to_string());
        Some(Staging { dir, next: Default::default() })
    }

    /// Copies `path` to a fresh local folder under its own name (some
    /// readers go by the extension), hashing the bytes on the way.
    fn copy(&self, path: &Path, cancel: &AtomicBool) -> Result<(StagedFile, String)> {
        let name = path.file_name().ok_or_else(|| anyhow!("no file name"))?;
        let dir = self.dir.join(self.next.fetch_add(1, Ordering::Relaxed).to_string());
        std::fs::create_dir_all(&dir)?;
        let staged = StagedFile { file: dir.join(name), dir };
        let mut source = std::fs::File::open(path)?;
        let mut target = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&staged.file)?);
        let mut hasher = blake3::Hasher::new();
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Cancelled.into());
            }
            let count = match std::io::Read::read(&mut source, &mut buffer) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };
            hasher.update(&buffer[..count]);
            std::io::Write::write_all(&mut target, &buffer[..count])?;
        }
        std::io::Write::flush(&mut target)?;
        Ok((staged, hasher.finalize().to_hex().to_string()))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        // The process folder goes with its last run (fails while another
        // run still has copies in it).
        if let Some(process) = self.dir.parent() {
            let _ = std::fs::remove_dir(process);
        }
    }
}

/// A local copy of a network file; removed when dropped.
struct StagedFile {
    dir: PathBuf,
    file: PathBuf,
}

impl StagedFile {
    /// Extracts the copy; errors and page notes name the original file,
    /// never the temporary copy.
    fn extract(&self, extractor: &Extractor, original: &Path, cancel: &AtomicBool) -> Result<ExtractedDocument> {
        let copy = self.file.display().to_string();
        let original = original.display().to_string();
        match extractor.extract_cancellable(&self.file, cancel) {
            Ok(mut document) => {
                for page in &mut document.pages {
                    if let Some(error) = page.error.as_mut() {
                        *error = error.replace(&copy, &original);
                    }
                }
                Ok(document)
            }
            Err(error) if is_cancelled(&error) => Err(error),
            Err(error) => Err(anyhow!(format!("{error:#}").replace(&copy, &original))),
        }
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn content_hash(path: &Path, cancel: &AtomicBool) -> Result<String> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Cancelled.into());
    }
    hash_reader(std::fs::File::open(path)?, cancel)
}

fn hash_reader(mut reader: impl std::io::Read, cancel: &AtomicBool) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(Cancelled.into());
        }
        let count = match reader.read(&mut buffer) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        if count == 0 {
            return Ok(hasher.finalize().to_hex().to_string());
        }
        hasher.update(&buffer[..count]);
    }
}

/// (folder id, path, size, mtime seconds, mtime fraction) to (re)index.
type WorkItem = (i64, PathBuf, i64, i64, u32, Option<String>);

/// False for pure access events (open, read, close without writing): the
/// indexer's own reads produce them (inotify reports `IN_OPEN`), and after a
/// cancel they would re-queue exactly the files the user stopped.
fn may_change_content(kind: &notify::EventKind) -> bool {
    use notify::event::{AccessKind, AccessMode};
    match kind {
        notify::EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        notify::EventKind::Access(_) => false,
        _ => true,
    }
}

/// A supported file whose kind is among the folder's selected `kinds`.
fn is_selected(path: &Path, kinds: &[FileKind]) -> bool {
    FileKind::from_path(path).is_some_and(|kind| kinds.contains(&kind))
}

/// Office lock/temp files (~$x.docx) and partial downloads are skipped.
fn is_temporary(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map_or(false, |n| n.starts_with("~$") || n.ends_with(".tmp") || n.ends_with(".partial"))
}

/// Orders `hits` by `sort` with the catalog's (size, modified) per path.
/// Stable: equal keys keep their relevance order.
/// Removes the folders of archive members opened more than `age` ago; the
/// program that opened one has long had the file.
fn remove_old_copies(root: &Path, age: Duration) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|e| e > age);
        if !old {
            continue;
        }
        clear_readonly(&entry.path());
        let _ = std::fs::remove_dir_all(entry.path());
    }
}

/// Read-only files block folder removal on Windows.
fn clear_readonly(dir: &Path) {
    for file in walkdir::WalkDir::new(dir).follow_links(false).into_iter().flatten() {
        if let Ok(meta) = file.metadata() {
            let mut permissions = meta.permissions();
            if permissions.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                permissions.set_readonly(false);
                let _ = std::fs::set_permissions(file.path(), permissions);
            }
        }
    }
}

fn sort_hits(hits: &mut [FusedHit], sort: SearchSort, keys: &HashMap<String, (i64, i64)>) {
    use std::cmp::Reverse;
    let file_name = |path: &str| path.rsplit(['\\', '/']).next().unwrap_or(path).to_string();
    let folder = |path: &str| match path.rfind(['\\', '/']) {
        Some(at) => path[..at].to_string(),
        None => String::new(),
    };
    let size = |path: &str| keys.get(path).map_or(0, |k| k.0);
    let modified = |path: &str| keys.get(path).map_or(0, |k| k.1);
    match sort {
        SearchSort::Relevance => {}
        SearchSort::Newest => hits.sort_by_cached_key(|h| Reverse(modified(&h.path))),
        SearchSort::Oldest => hits.sort_by_cached_key(|h| modified(&h.path)),
        SearchSort::Largest => hits.sort_by_cached_key(|h| Reverse(size(&h.path))),
        SearchSort::Smallest => hits.sort_by_cached_key(|h| size(&h.path)),
        SearchSort::NameAsc => hits.sort_by_cached_key(|h| crate::turkish::collation_key(&file_name(&h.path))),
        SearchSort::NameDesc => hits.sort_by_cached_key(|h| Reverse(crate::turkish::collation_key(&file_name(&h.path)))),
        SearchSort::Folder => hits.sort_by_cached_key(|h| {
            (crate::turkish::collation_key(&folder(&h.path)), crate::turkish::collation_key(&file_name(&h.path)))
        }),
    }
}

#[cfg(test)]
#[path = "engine_lifecycle_tests.rs"]
mod lifecycle_tests;

#[cfg(test)]
#[path = "pack_tests.rs"]
mod pack_tests;

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write;

    use super::*;
    use crate::index::PageHit;
    use crate::model::PageText;

    /// The marks on a scanned page: every OCR word that a query term
    /// falls in is marked (folded the way the text is), and no other.
    #[test]
    fn matched_boxes_mark_the_words_the_query_finds() {
        let word = |text: &str, x: f32| WordBox { text: text.into(), x, y: 0.1, w: 0.05, h: 0.02 };
        let words = vec![word("Kira", 0.1), word("bedeli", 0.2), word("ÖDENDİ.", 0.3), word("tarih", 0.4)];
        let marked = |q: &str| -> Vec<String> {
            let matcher = Matcher::new(&query_terms(q), &crate::index::SearchOptions::default());
            matched_boxes(&words, &matcher).into_iter().map(|b| b.text).collect()
        };
        assert_eq!(marked("ödendi kira"), ["Kira", "ÖDENDİ."]);
        assert_eq!(marked("bedel"), ["bedeli"]);
        assert!(marked("fatura").is_empty());
        assert!(matched_boxes(&[], &Matcher::new(&query_terms("kira"), &crate::index::SearchOptions::default())).is_empty());
    }

    /// A folder of this name is read like a network share (see `is_remote`).
    pub(crate) const NETWORK_SHARE_STAND_IN: &str = "ag-paylasimi";

    /// Minimal DOCX (stored, uncompressed: same text length → same size).
    pub(crate) fn write_docx(path: &Path, text: &str) {
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .last_modified_time(zip::DateTime::default());
        zip.start_file("word/document.xml", options).unwrap();
        write!(
            zip,
            r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body></w:document>"#
        )
        .unwrap();
        zip.finish().unwrap();
    }

    /// Engine without pdfium or Tesseract: DOCX/XLSX still index.
    pub(crate) fn test_engine(data: &Path) -> Arc<Engine> {
        let engine = Engine::open(
            EnginePaths {
                data_dir: data.to_path_buf(),
                pdfium_dir: data.join("no-pdfium"),
                ocr: OcrConfig {
                    binary: data.join("no-tesseract"),
                    tessdata: data.join("no-tessdata"),
                    language: "tur".into(),
                    timeout: Duration::from_secs(5),
                    threads: 1,
                },
                ocr_jobs: 2,
                deskew: false,
                embed: None,
            },
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
        .unwrap();
        engine.wait_ready();
        engine
    }

    pub(crate) fn request(query: &str, limit: usize, offset: usize) -> SearchRequest {
        SearchRequest { query: query.into(), kinds: vec![], modified_after: None, modified_before: None, min_size: None, max_size: None, folder_id: None, sort: SearchSort::Relevance, limit, offset }
    }

    #[test]
    fn embedding_progress_preserves_file_counts_and_clears_details_on_exit() {
        let dir = tempfile::tempdir().unwrap();
        let engine = test_engine(&dir.path().join("data"));
        let worker = engine.detached_worker();
        worker.emit(
            |p| {
                *p = IndexProgress::start(IndexPhase::Embedding, false);
                p.total = 913;
                p.done = 7;
                p.current = Some("big.txt".into());
                p.chunks_done = Some(8);
                p.chunks_total = Some(256);
                p.embedding_elapsed_secs = Some(2);
            },
            None,
        );
        let json = serde_json::to_value(engine.progress()).unwrap();
        assert_eq!(json["phase"], "embedding");
        assert_eq!((json["done"].as_u64(), json["total"].as_u64()), (Some(7), Some(913)));
        assert_eq!((json["chunksDone"].as_u64(), json["chunksTotal"].as_u64()), (Some(8), Some(256)));
        assert_eq!(json["embeddingElapsedSecs"], 2);
        worker.emit(|p| p.phase = IndexPhase::Committing, None);
        let json = serde_json::to_value(engine.progress()).unwrap();
        assert!(json.get("chunksDone").is_none());
        assert!(json.get("chunksTotal").is_none());
        assert!(json.get("embeddingElapsedSecs").is_none());
        assert_eq!(engine.progress().done, 7);

        worker.emit(
            |p| {
                p.phase = IndexPhase::Embedding;
                p.chunks_done = Some(0);
                p.chunks_total = Some(32);
                p.embedding_elapsed_secs = Some(4);
            },
            None,
        );
        worker.settle(&Err(Cancelled.into()), None);
        let progress = engine.progress();
        assert_eq!(progress.phase, IndexPhase::Idle);
        assert!(progress.cancelled);
        assert!(progress.chunks_done.is_none() && progress.chunks_total.is_none() && progress.embedding_elapsed_secs.is_none());
    }

    /// `with_heartbeat` has returned (or unwound): its timer thread is
    /// joined and the heartbeat closure — the only sender — is dropped. Ticks
    /// sent before that may still sit in the channel (a loaded machine runs
    /// the 10 ms timer more often than the operation reads it); once they are
    /// drained the channel must report `Disconnected` at once, never wait.
    fn assert_heartbeat_stopped(receiver: &Receiver<()>) {
        let leftover = receiver.try_iter().count();
        assert_eq!(
            receiver.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected),
            "heartbeat still alive after {leftover} queued ticks"
        );
    }

    #[test]
    fn blocking_embedding_operation_has_heartbeats_and_stops_on_error() {
        let (ticks, receiver) = channel();
        let result = with_heartbeat(
            Duration::from_millis(10),
            || {
                // Simulate a model run that blocks without reporting chunks.
                // Generous waits: only how long a tick takes under load.
                receiver.recv_timeout(Duration::from_secs(30)).unwrap();
                receiver.recv_timeout(Duration::from_secs(30)).unwrap();
                Err::<(), _>("model failure")
            },
            move || { let _ = ticks.send(()); },
        );
        assert_eq!(result, Err("model failure"));
        assert_heartbeat_stopped(&receiver);
    }

    #[test]
    fn embedding_heartbeat_joins_even_when_the_operation_panics() {
        let (ticks, receiver) = channel();
        let result = std::panic::catch_unwind(|| {
            with_heartbeat(
                Duration::from_millis(10),
                || {
                    receiver.recv_timeout(Duration::from_secs(30)).unwrap();
                    panic!("simulated embedding panic");
                },
                move || { let _ = ticks.send(()); },
            );
        });
        assert!(result.is_err());
        assert_heartbeat_stopped(&receiver);
    }

    #[test]
    fn removing_a_folder_notifies_observers_after_unlocking_the_updated_index() {
        let dir = tempfile::tempdir().unwrap();
        let removed = dir.path().join("kaldirilan");
        let retained = dir.path().join("kalan");
        std::fs::create_dir_all(&removed).unwrap();
        std::fs::create_dir_all(&retained).unwrap();
        std::fs::write(removed.join("bir.txt"), "kira sözleşmesi").unwrap();
        std::fs::write(retained.join("iki.txt"), "kira sözleşmesi").unwrap();
        let mut engine = test_engine(&dir.path().join("data"));
        let id = engine.index_folder_blocking(&key(&removed), &|_| {}).unwrap();
        engine.index_folder_blocking(&key(&retained), &|_| {}).unwrap();
        assert_eq!(engine.search(&request("kira", 20, 0)).unwrap().total, 2);
        let observed = Arc::new(Mutex::new(Vec::new()));
        let probe = Arc::new(Mutex::new(None::<std::sync::Weak<Engine>>));
        let sink: ChangedSink = {
            let observed = observed.clone();
            let probe = probe.clone();
            Arc::new(move |count| {
                let engine = probe.lock().as_ref().unwrap().upgrade().unwrap();
                // Fail immediately instead of hanging if the callback is
                // accidentally moved back under either engine lock.
                assert!(engine.catalog.try_lock().is_some(), "observer must not hold the catalog lock");
                assert!(engine.scan.try_lock().is_some(), "observer must not hold the scan lock");
                let response = engine.search(&request("kira", 20, 0)).unwrap();
                observed.lock().push((count, response.total, response.hits.into_iter().map(|h| h.path).collect::<Vec<_>>()));
            })
        };
        Arc::get_mut(&mut engine).expect("only this test owns the engine").on_changed = sink;
        *probe.lock() = Some(Arc::downgrade(&engine));
        engine.remove_folder(id).unwrap();
        assert_eq!(*observed.lock(), vec![(1, 1, vec![key(&retained.join("iki.txt"))])]);
        assert_eq!(engine.folders().unwrap().len(), 1);
    }

    #[test]
    fn worker_change_observers_can_search_without_holding_the_catalog_lock() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("belgeler");
        std::fs::create_dir_all(&docs).unwrap();
        // Reach the intermediate commit as well as the final scan callback.
        for i in 0..COMMIT_EVERY {
            std::fs::write(docs.join(format!("kira-{i}.txt")), "kira sözleşmesi").unwrap();
        }
        let engine = test_engine(&dir.path().join("data"));
        let id = engine.ensure_folder(&key(&docs)).unwrap();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let mut worker = engine.detached_worker();
        worker.on_changed = {
            let probe = Arc::downgrade(&engine);
            let observed = observed.clone();
            Arc::new(move |count| {
                let Some(engine) = probe.upgrade() else { return };
                // Fail before searching instead of hanging if a temporary
                // catalog guard ever survives into this callback again.
                assert!(engine.catalog.try_lock().is_some(), "observer must not hold the catalog lock");
                assert_eq!(engine.search(&request("kira", 200, 0)).unwrap().total, count as usize);
                observed.lock().push(count);
            })
        };
        // Exercise the same synchronous scan path as index_folder_blocking,
        // with a change observer instead of the detached worker's no-op.
        // Worker callbacks may still run under the scan and writer locks.
        let _scan = engine.scan.lock();
        worker.scan_folders(&[(id, key(&docs))], None).unwrap();
        worker.rebuild_index().unwrap();
        worker.update_paths(vec![docs.clone()]).unwrap();
        engine.catalog.lock().set_folder_kinds(id, &[FileKind::Pdf]).unwrap();
        worker.purge(id).unwrap();
        assert_eq!(*observed.lock(), vec![COMMIT_EVERY as i64; 4].into_iter().chain([0]).collect::<Vec<_>>());
    }

    #[test]
    fn search_total_counts_every_matching_file() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("belgeler");
        std::fs::create_dir_all(&docs).unwrap();
        for i in 0..35 {
            write_docx(&docs.join(format!("fatura-{i:02}.docx")), &format!("Fatura numarası {i} tutar"));
        }
        write_docx(&docs.join("liste.docx"), "Tahsilat listesi");
        let engine = test_engine(&dir.path().join("data"));
        engine.index_folder_blocking(docs.to_str().unwrap(), &|_| {}).unwrap();

        let first = engine.search(&request("fatura", 10, 0)).unwrap();
        assert_eq!((first.hits.len(), first.total), (10, 35));
        let last = engine.search(&request("fatura", 10, 30)).unwrap();
        assert_eq!((last.hits.len(), last.total), (5, 35));
    }

    /// Any order but relevance sorts the whole result set, so later pages
    /// continue it, and an export writes every result in that order.
    #[test]
    fn sorted_results_cover_every_match_and_export_in_that_order() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("belgeler");
        for folder in ["a-klasör", "b-klasör"] {
            std::fs::create_dir_all(docs.join(folder)).unwrap();
        }
        // (name, folder, age in days); sizes grow with the position.
        let files = [("çizelge.txt", "a-klasör", 3u64), ("dosya10.txt", "b-klasör", 1), ("dosya2.txt", "a-klasör", 2), ("cari.txt", "b-klasör", 4)];
        for (i, (name, folder, age)) in files.iter().enumerate() {
            let path = docs.join(folder).join(name);
            std::fs::write(&path, format!("kira bedeli {}", "x".repeat(i * 10))).unwrap();
            let when = SystemTime::now() - Duration::from_secs(86_400 * age);
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(when).unwrap();
        }
        let engine = test_engine(&dir.path().join("data"));
        engine.index_folder_blocking(docs.to_str().unwrap(), &|_| {}).unwrap();
        let sorted = |sort: SearchSort, limit: usize, offset: usize| {
            let mut r = request("kira", limit, offset);
            r.sort = sort;
            r
        };
        let names = |sort: SearchSort, limit: usize, offset: usize| -> Vec<String> {
            let response = engine.search(&sorted(sort, limit, offset)).unwrap();
            assert_eq!(response.total, 4);
            response.hits.into_iter().map(|h| h.file_name).collect()
        };
        assert_eq!(names(SearchSort::NameAsc, 10, 0), ["cari.txt", "çizelge.txt", "dosya2.txt", "dosya10.txt"]);
        assert_eq!(names(SearchSort::NameDesc, 10, 0), ["dosya10.txt", "dosya2.txt", "çizelge.txt", "cari.txt"]);
        assert_eq!(names(SearchSort::Newest, 10, 0), ["dosya10.txt", "dosya2.txt", "çizelge.txt", "cari.txt"]);
        assert_eq!(names(SearchSort::Oldest, 2, 0), ["cari.txt", "çizelge.txt"]);
        assert_eq!(names(SearchSort::Oldest, 2, 2), ["dosya2.txt", "dosya10.txt"], "page 2 continues the whole order");
        assert_eq!(names(SearchSort::Largest, 10, 0), ["cari.txt", "dosya2.txt", "dosya10.txt", "çizelge.txt"]);
        assert_eq!(names(SearchSort::Smallest, 1, 0), ["çizelge.txt"]);
        assert_eq!(names(SearchSort::Folder, 10, 0), ["çizelge.txt", "dosya2.txt", "cari.txt", "dosya10.txt"]);

        let labels = crate::export::ExportLabels { sheet: "Sonuçlar".into(), headers: vec![], kinds: HashMap::new() };
        let all = sorted(SearchSort::NameAsc, 1, 0);
        let csv = dir.path().join("sonuc.csv");
        let rows = engine.export_results(&all, crate::export::ExportFormat::Csv, &labels, &csv).unwrap();
        assert_eq!(rows, 4, "every result, not the one-row page");
        let text = std::fs::read_to_string(&csv).unwrap();
        let exported: Vec<&str> = text.trim_start_matches('\u{feff}').lines().skip(1).map(|l| l.split(';').nth(1).unwrap()).collect();
        assert_eq!(exported, ["cari.txt", "çizelge.txt", "dosya2.txt", "dosya10.txt"]);

        let xlsx = dir.path().join("sonuc.xlsx");
        assert_eq!(engine.export_results(&all, crate::export::ExportFormat::Xlsx, &labels, &xlsx).unwrap(), 4);
        let mut book = zip::ZipArchive::new(std::fs::File::open(&xlsx).unwrap()).unwrap();
        let mut sheet = String::new();
        book.by_name("xl/worksheets/sheet1.xml").unwrap().read_to_string(&mut sheet).unwrap();
        let at = |name: &str| sheet.find(name).unwrap_or_else(|| panic!("{name} not in the sheet"));
        assert!(at("cari.txt") < at("çizelge.txt") && at("çizelge.txt") < at("dosya2.txt") && at("dosya2.txt") < at("dosya10.txt"));
    }

    #[test]
    fn a_file_inside_an_archive_opens_from_its_page() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("belgeler");
        std::fs::create_dir_all(&docs).unwrap();
        let mut zip = zip::ZipWriter::new(std::fs::File::create(docs.join("paket.zip")).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for (name, text) in [("2023/not.txt", "eski demirbaş listesi"), ("2024/not.txt", "yeni demirbaş listesi")] {
            zip.start_file(name, options).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        std::fs::write(docs.join("düz.txt"), "demirbaş").unwrap();
        let engine = test_engine(&dir.path().join("data"));
        engine.index_folder_blocking(docs.to_str().unwrap(), &|_| {}).unwrap();
        let hits = engine.search(&request("demirbaş", 5, 0)).unwrap().hits;
        let archive = hits.iter().find(|h| h.file_name == "paket.zip").unwrap().path.clone();
        let plain = hits.iter().find(|h| h.file_name == "düz.txt").unwrap().path.clone();

        let copy = engine.extract_archive_member(&archive, 2).unwrap();
        assert_eq!(copy.file_name().unwrap(), "not.txt");
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "yeni demirbaş listesi");
        assert!(std::fs::metadata(&copy).unwrap().permissions().readonly());
        assert_eq!(error_code(engine.extract_archive_member(&archive, 0).unwrap_err()), Some("member_unavailable"));
        assert_eq!(error_code(engine.extract_archive_member(&plain, 0).unwrap_err()), Some("member_unavailable"));
        let folder = copy.parent().unwrap();
        clear_readonly(folder);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn field_only_queries_list_files_with_the_date_marked() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("belgeler");
        std::fs::create_dir_all(docs.join("muhasebe")).unwrap();
        std::fs::write(docs.join("muhasebe").join("kira-mart.txt"), "Ödeme 12 Mart 2024 tarihinde yapıldı.").unwrap();
        std::fs::write(docs.join("not.txt"), "Toplantı 05.01.2023 günü yapıldı.").unwrap();
        write_docx(&docs.join("teklif.docx"), "Teklif 2024-03-20 tarihine kadar geçerlidir.");
        let engine = test_engine(&dir.path().join("data"));
        engine.index_folder_blocking(docs.to_str().unwrap(), &|_| {}).unwrap();
        let names = |query: &str| {
            let mut names: Vec<String> = engine.search(&request(query, 20, 0)).unwrap().hits.into_iter().map(|h| h.file_name).collect();
            names.sort();
            names
        };
        assert_eq!(names("tarih:03.2024"), ["kira-mart.txt", "teklif.docx"]);
        assert_eq!(names("tarih:2023"), ["not.txt"]);
        assert_eq!(names("klasör:muhasebe"), ["kira-mart.txt"]);
        assert_eq!(names("tür:word tarih:2024"), ["teklif.docx"]);
        assert_eq!(names("tarih:2024 -ad:teklif"), ["kira-mart.txt"]);
        assert_eq!(names("ödeme tarih:2024"), ["kira-mart.txt"], "words and fields together");
        let march = engine.search(&request("tarih:12.03.2024", 20, 0)).unwrap();
        assert_eq!(march.total, 1);
        let snippet = &march.hits[0].snippets[0];
        let units: Vec<u16> = snippet.text.encode_utf16().collect();
        let marked: Vec<String> = snippet.highlights.iter().map(|&(a, b)| String::from_utf16(&units[a..b]).unwrap()).collect();
        assert_eq!(marked, ["12 Mart 2024"]);
        assert_eq!(error_code(engine.search_timed(&request("-tür:pdf", 5, 0)).unwrap_err()), Some("query_empty"));
    }

    /// the timed search is the search — same hits, scores,
    /// snippets and total — plus a stage breakdown that adds up.
    #[test]
    fn timed_search_returns_the_same_results_and_its_stages() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("belgeler");
        std::fs::create_dir_all(&docs).unwrap();
        for i in 0..12 {
            write_docx(&docs.join(format!("kira-{i:02}.docx")), &format!("Kira sözleşmesi {i} depozito bedeli ödendi"));
        }
        let engine = test_engine(&dir.path().join("data"));
        engine.index_folder_blocking(docs.to_str().unwrap(), &|_| {}).unwrap();
        for query in ["kira sözleşmesi", "depozito", "\"kira sözleşmesi 3\""] {
            let plain = engine.search(&request(query, 5, 2)).unwrap();
            let (timed, timing) = engine.search_timed(&request(query, 5, 2)).unwrap();
            assert_eq!(serde_json::to_value(&plain.hits).unwrap(), serde_json::to_value(&timed.hits).unwrap(), "{query}");
            assert_eq!(plain.total, timed.total);
            let stages = timing.embed + timing.bm25 + timing.coverage + timing.fusion + timing.snippets;
            assert!(timing.total >= stages - 0.5 && stages >= 0.0 && timing.vectors <= timing.fusion + 0.5, "{timing:?}");
        }
        // This fixture has no embedder, so exercise coverage directly too.
        // Every page contains both terms: instrumentation must retain full
        // coverage while accounting for each count and each prefix read.
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let results = engine.index.search_counted("kira sözleşmesi", &filter, 12).unwrap();
        let hybrid = HybridOptions::default();
        let mut pages = HashMap::new();
        let mut timing = SearchTiming::default();
        let coverage = engine.head_coverage("kira sözleşmesi", &results, &hybrid, &mut pages, &mut timing);
        assert_eq!(coverage, vec![1.0; hybrid.bm25_head.min(results.hits.len())]);
        assert_eq!(timing.coverage_terms.iter().map(|(term, _)| term.clone()).collect::<Vec<_>>(), query_terms("kira sözleşmesi"));
        assert_eq!(timing.coverage_page_reads, coverage.len());
        assert_eq!(timing.coverage_bytes, pages.values().map(|page| page.text.len()).sum::<usize>());
        assert!(timing.coverage_counts >= timing.coverage_terms.iter().map(|(_, elapsed)| elapsed).sum::<f64>());
        assert_eq!(error_code(engine.search_timed(&request("  ", 5, 0)).unwrap_err()), Some("query_empty"));
    }

    #[test]
    fn a_required_phrase_drops_vector_only_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let engine = test_engine(&dir.path().join("data"));
        // A file that matched the BM25 side, and one only the vector side
        // could have produced.
        engine.vectors.set("/bm25.pdf", FileKind::Pdf, 1, &[(0usize, vec![1.0, 0.0])]);
        engine.vectors.set("/sem.pdf", FileKind::Pdf, 1, &[(0usize, vec![1.0, 0.0])]);
        let results = SearchResults {
            hits: vec![PageHit { path: "/bm25.pdf".into(), page: 0, score: 5.0 }],
            total_files: 1,
            matched_paths: HashSet::from(["/bm25.pdf".to_string()]),
        };
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let hybrid = HybridOptions::default();
        let query = [1.0f32, 0.0];

        // Open query: the vector-only file joins the fused list.
        let catalog = engine.catalog.lock();
        let open = engine.fused_hits(&catalog, "kira", &HashMap::new(), &results, &[], Some(&query), &filter, &hybrid, false, 10, &mut 0.0);
        assert!(open.iter().any(|h| h.path == "/sem.pdf" && h.semantic_only));

        // Same candidates, phrase required: only the BM25-matched file stays.
        let gated = engine.fused_hits(&catalog, "kira", &HashMap::new(), &results, &[], Some(&query), &filter, &hybrid, true, 10, &mut 0.0);
        assert_eq!(gated.len(), 1);
        assert_eq!(gated[0].path, "/bm25.pdf");
        assert!(!gated[0].semantic_only);

        // A number/code query drops vector-only look-alikes ...
        let code = engine.fused_hits(&catalog, "fatura 1548", &HashMap::new(), &results, &[], Some(&query), &filter, &hybrid, false, 10, &mut 0.0);
        assert_eq!(code.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(), ["/bm25.pdf"]);
        // ... and with no keyword match at all the answer is empty.
        let none = SearchResults { hits: vec![], total_files: 0, matched_paths: HashSet::new() };
        assert!(engine.fused_hits(&catalog, "1548", &HashMap::new(), &none, &[], Some(&query), &filter, &hybrid, false, 10, &mut 0.0).is_empty());
        // A floor at or below the cosine lets them through again.
        let lenient = HybridOptions { code_vec_only_cosine: 0.9, ..hybrid };
        assert_eq!(engine.fused_hits(&catalog, "1548", &HashMap::new(), &none, &[], Some(&query), &filter, &lenient, false, 10, &mut 0.0).len(), 2);
    }

    #[test]
    fn files_without_an_embedder_stay_unembedded_for_backfill() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("belgeler");
        std::fs::create_dir_all(&docs).unwrap();
        write_docx(&docs.join("kira.docx"), "kira sozlesmesi");
        std::fs::write(docs.join("bos.txt"), "").unwrap();
        let engine = test_engine(&dir.path().join("data"));
        engine.index_folder_blocking(docs.to_str().unwrap(), &|_| {}).unwrap();

        // No model bundled: a file with readable text must keep embedded=0
        // so a later backfill embeds it; a file with nothing to embed stays
        // out of the pending list either way.
        let pending = engine.catalog.lock().unembedded_paths().unwrap();
        assert_eq!(pending, [key(&docs.join("kira.docx"))]);
        assert!(engine.failures(None).unwrap().is_empty());
    }

    #[test]
    fn reindexing_a_registered_folder_is_a_rescan_not_a_deadlock() {
        // The second run takes `folder_duplicate`, which re-locks the
        // catalog. A match-scrutinee guard once kept that lock across the
        // arm and deadlocked the call (non-reentrant mutex).
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("belgeler");
        std::fs::create_dir_all(&docs).unwrap();
        write_docx(&docs.join("tek.docx"), "Kira sözleşmesi");
        let engine = test_engine(&dir.path().join("data"));
        let path = docs.to_str().unwrap();
        let first = engine.index_folder_blocking(path, &|_| {}).unwrap();
        let second = engine.index_folder_blocking(path, &|_| {}).unwrap();
        assert_eq!(first, second);
    }

    fn paths(engine: &Engine, query: &str) -> Vec<String> {
        let mut out: Vec<String> = engine.search(&request(query, 50, 0)).unwrap().hits.into_iter().map(|h| h.path).collect();
        out.sort();
        out
    }

    fn key(path: &Path) -> String {
        path.to_str().unwrap().to_string()
    }

    #[test]
    fn deleting_a_subfolder_drops_its_records() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        let old = root.join("2025");
        std::fs::create_dir_all(&old).unwrap();
        write_docx(&old.join("a.docx"), "kira sozlesmesi");
        write_docx(&old.join("b.docx"), "kira bedeli");
        write_docx(&root.join("c.docx"), "kira makbuzu");
        let engine = test_engine(&dir.path().join("data"));
        engine.index_folder_blocking(&key(&root), &|_| {}).unwrap();
        assert_eq!(paths(&engine, "kira").len(), 3);

        std::fs::remove_dir_all(&old).unwrap();
        // The watcher reports only the directory path for a folder delete.
        engine.detached_worker().update_paths(vec![old.clone()]).unwrap();
        assert_eq!(paths(&engine, "kira"), [key(&root.join("c.docx"))]);
        assert_eq!(engine.folders().unwrap()[0].indexed_count, 1);
    }

    #[test]
    fn renaming_a_subfolder_moves_its_records() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        let old = root.join("eski");
        let new = root.join("yeni");
        std::fs::create_dir_all(&old).unwrap();
        write_docx(&old.join("a.docx"), "fatura sozlesme");
        let engine = test_engine(&dir.path().join("data"));
        engine.index_folder_blocking(&key(&root), &|_| {}).unwrap();

        std::fs::rename(&old, &new).unwrap();
        engine.detached_worker().update_paths(vec![old.clone(), new.clone()]).unwrap();
        assert_eq!(paths(&engine, "fatura"), [key(&new.join("a.docx"))]);
        assert!(engine.document(&key(&old.join("a.docx")), "").is_err(), "ghost record left behind");
        assert!(engine.failures(None).unwrap().is_empty());
    }

    #[test]
    fn a_missing_root_keeps_its_records_and_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        std::fs::create_dir_all(&root).unwrap();
        write_docx(&root.join("a.docx"), "dilekce basvuru");
        let engine = test_engine(&dir.path().join("data"));
        engine.index_folder_blocking(&key(&root), &|_| {}).unwrap();
        assert!(!engine.folders().unwrap()[0].missing);

        let parked = dir.path().join("park");
        std::fs::rename(&root, &parked).unwrap();
        let worker = engine.detached_worker();
        worker.update_paths(vec![root.clone()]).unwrap();
        worker.update_paths(vec![root.join("a.docx")]).unwrap();
        worker.handle(Job::All).unwrap();
        let folder = &engine.folders().unwrap()[0];
        assert!(folder.missing);
        assert_eq!(folder.indexed_count, 1, "records must survive a missing root");
        assert_eq!(paths(&engine, "dilekce").len(), 1);

        std::fs::rename(&parked, &root).unwrap();
        assert!(!engine.folders().unwrap()[0].missing);
        engine.reindex(None).unwrap();
    }

    /// OCR is unavailable in the test engine, so a scanned image can only
    /// become searchable by reusing the pages of an identical file.
    #[test]
    fn a_copied_scan_reuses_stored_pages_instead_of_ocr() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        std::fs::create_dir_all(&root).unwrap();
        let engine = test_engine(&dir.path().join("data"));
        engine.index_folder_blocking(&key(&root), &|_| {}).unwrap();

        let original = root.join("tarama.png");
        std::fs::write(&original, b"\x89PNG fake scan bytes").unwrap();
        let pages = [PageText::new(0, "Taranmış kira sözleşmesi".into(), TextSource::Ocr, Some(0.92))];
        let record = FileRecord {
            path: key(&original),
            folder_id: 1,
            kind: FileKind::Image,
            size: 1,
            modified: 1,
            modified_subsec: Some(0),
            page_count: 1,
            ocr_pages: 1,
            low_confidence_pages: 0,
            failed_pages: 0,
            content_hash: Some(content_hash(&original, &AtomicBool::new(false)).unwrap()),
            ocr_language: Some("tur".into()),
        };
        engine.catalog.lock().store(&record, &pages, &[], None, true, 1).unwrap();

        let copy = root.join("alt").join("kopya.png");
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::copy(&original, &copy).unwrap();
        engine.detached_worker().update_paths(vec![copy.clone()]).unwrap();
        assert_eq!(paths(&engine, "sözleşmesi"), [key(&copy)]);
        let view = engine.document(&key(&copy), "kira").unwrap();
        assert_eq!(view.pages[0].confidence, Some(0.92));
        assert!(engine.failures(None).unwrap().is_empty());

        // A moved file whose only source is the path vanishing in the same
        // batch: vanished records are dropped after reuse, not before.
        std::fs::remove_file(&original).unwrap();
        engine.detached_worker().update_paths(vec![original.clone()]).unwrap();
        assert_eq!(paths(&engine, "kira"), [key(&copy)]);
        let moved = root.join("tasindi.png");
        std::fs::rename(&copy, &moved).unwrap();
        engine.detached_worker().update_paths(vec![copy.clone(), moved.clone()]).unwrap();
        assert_eq!(paths(&engine, "kira"), [key(&moved)]);
    }

    #[test]
    fn page_images_render_pdf_pages_and_are_cached() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        std::fs::create_dir_all(&root).unwrap();
        let pdfium_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/pdfium");
        let library = pdfium_render::prelude::Pdfium::pdfium_platform_library_name_at_path(&pdfium_dir);
        if !Path::new(&library).exists() {
            eprintln!("skipped: bundled pdfium unavailable");
            return;
        }
        {
            use pdfium_render::prelude::*;
            let pdfium = match Pdfium::bind_to_library(&library) {
                Ok(bindings) => Pdfium::new(bindings),
                Err(PdfiumError::PdfiumLibraryBindingsAlreadyInitialized) => Pdfium::default(),
                Err(error) => panic!("{error}"),
            };
            let mut document = pdfium.create_new_pdf().unwrap();
            let font = document.fonts_mut().helvetica();
            for text in ["Kira sozlesmesi birinci sayfa metni", "Ikinci sayfa kira bedeli metni"] {
                let mut page = document.pages_mut().create_page_at_end(PdfPagePaperSize::a4()).unwrap();
                page.objects_mut()
                    .create_text_object(PdfPoints::new(50.0), PdfPoints::new(700.0), text, font, PdfPoints::new(14.0))
                    .unwrap();
            }
            document.save_to_file(&root.join("kira.pdf")).unwrap();
        }
        write_docx(&root.join("not.docx"), "kira notu");
        let data = dir.path().join("data");
        let engine = Engine::open(
            EnginePaths {
                data_dir: data.clone(),
                pdfium_dir,
                ocr: OcrConfig {
                    binary: data.join("no-tesseract"),
                    tessdata: data.join("no-tessdata"),
                    language: "tur".into(),
                    timeout: Duration::from_secs(5),
                    threads: 1,
                },
                ocr_jobs: 1,
                deskew: false,
                embed: None,
            },
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
        .unwrap();
        engine.index_folder_blocking(&key(&root), &|_| {}).unwrap();
        let pdf = key(&root.join("kira.pdf"));
        assert!(engine.failures(None).unwrap().is_empty(), "{:?}", engine.failures(None).unwrap());

        let image = engine.page_image(&pdf, 1, 400).unwrap();
        assert_eq!((image.page, image.width), (1, 400));
        assert!(image.height > 500, "A4 aspect: {}", image.height);
        assert!(image.data_url.starts_with("data:image/jpeg;base64,/9j/"), "JPEG data URL");
        assert_eq!(engine.page_image(&pdf, 0, 10).unwrap().width, PAGE_IMAGE_MIN_WIDTH, "width is clamped");

        // Cached: still served after the file disappears.
        std::fs::rename(root.join("kira.pdf"), dir.path().join("moved.pdf")).unwrap();
        assert_eq!(engine.page_image(&pdf, 1, 400).unwrap().data_url, image.data_url);
        let error = engine.page_image(&pdf, 0, 600).unwrap_err();
        assert_eq!(error.downcast_ref::<EngineError>().map(EngineError::code), Some("file_missing"));

        let code = |path: &str, page| engine.page_image(path, page, 400).unwrap_err().downcast_ref::<EngineError>().map(EngineError::code);
        assert_eq!(code(&pdf, 2), Some("preview_unavailable"), "page out of range");
        assert_eq!(code(&key(&root.join("not.docx")), 0), Some("preview_unavailable"));
        assert_eq!(code("nowhere.pdf", 0), Some("not_indexed"));
    }

    /// Operators narrow whole files: `-` and DEĞİL exclude a file that has
    /// the word on any page, VE requires both, YAKIN/n wants the two words
    /// close together, `*` completes a word. Plain queries are unchanged.
    #[test]
    fn search_operators_narrow_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("operatorler");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "kira sözleşmesi ve depozito bedeli").unwrap();
        std::fs::write(root.join("b.txt"), "kira sözleşmesi imzalandı").unwrap();
        std::fs::write(root.join("c.txt"), "kira bedeli on beş gün içinde ödenir").unwrap();
        let engine = test_engine(&dir.path().join("data"));
        engine.add_folder(&key(&root), None).unwrap();
        flush(&engine);
        let found = |query: &str| {
            let mut names: Vec<String> = engine
                .search(&request(query, 20, 0))
                .unwrap()
                .hits
                .into_iter()
                .map(|h| h.file_name)
                .collect();
            names.sort();
            names
        };
        assert_eq!(found("kira"), ["a.txt", "b.txt", "c.txt"]);
        assert_eq!(found("kira -depozito"), ["b.txt", "c.txt"]);
        assert_eq!(found("kira DEĞİL depozito"), ["b.txt", "c.txt"]);
        assert_eq!(found("kira VE depozito"), ["a.txt"]);
        assert_eq!(found("+depozito kira"), ["a.txt"]);
        assert_eq!(found("kira YAKIN/3 ödenir"), Vec::<String>::new());
        assert_eq!(found("kira YAKIN/7 ödenir"), ["c.txt"]);
        assert_eq!(found("imza*"), ["b.txt"]);
        assert_eq!(engine.search(&request("kira -depozito", 20, 0)).unwrap().total, 2);
    }

    /// `word~` reaches misspelled words, `word&` makes synonyms count fully,
    /// and the size bounds keep only files within them.
    #[test]
    fn fuzzy_synonym_and_size_filters() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("bulanik");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "sözleşme imzalandı").unwrap();
        std::fs::write(root.join("b.txt"), "sözleşme imzlndı ocr hatası, ocek ayı").unwrap();
        std::fs::write(root.join("c.txt"), "icar akdi").unwrap();
        std::fs::write(root.join("big.txt"), format!("muhasebe {}", "x ".repeat(5000))).unwrap();
        let engine = test_engine(&dir.path().join("data"));
        engine.add_folder(&key(&root), None).unwrap();
        flush(&engine);
        let found = |request: SearchRequest| {
            let mut names: Vec<String> = engine.search(&request).unwrap().hits.into_iter().map(|h| h.file_name).collect();
            names.sort();
            names
        };
        assert_eq!(found(request("imzalandı", 20, 0)), ["a.txt"]);
        assert_eq!(found(request("imzalandı~2", 20, 0)), ["a.txt", "b.txt"]);
        assert_eq!(found(request("ocak", 20, 0)), Vec::<String>::new());
        assert_eq!(found(request("ocak~", 20, 0)), ["b.txt"]);
        assert!(found(request("kira&", 20, 0)).contains(&"c.txt".to_string()));
        assert_eq!(found(request("muhasebe", 20, 0)), ["big.txt"]);
        let small = SearchRequest { max_size: Some(1000), ..request("muhasebe", 20, 0) };
        assert_eq!(found(small), Vec::<String>::new());
        let large = SearchRequest { min_size: Some(5000), ..request("muhasebe OR sözleşme", 20, 0) };
        assert_eq!(found(large), ["big.txt"]);
    }

    /// File names are searchable: an empty file (or a photo with no text)
    /// is found by its name, after the content matches, with `name_only`.
    /// Files on a network share are read once into a local copy (hashed on
    /// the way) and extracted from it: they are found like local files,
    /// copies are deduplicated by that hash, failures name the share path,
    /// and no copy is left behind.
    #[test]
    fn network_files_are_read_from_a_local_copy_that_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(NETWORK_SHARE_STAND_IN).join("Arşiv");
        std::fs::create_dir_all(root.join("alt")).unwrap();
        write_docx(&root.join("sozlesme.docx"), "kirasozlesmesi agdakibelge");
        std::fs::copy(root.join("sozlesme.docx"), root.join("alt").join("kopya.docx")).unwrap();
        std::fs::write(root.join("bozuk.docx"), b"this is no zip").unwrap();
        let engine = test_engine(&dir.path().join("data"));
        *engine.watcher.lock() = None;
        engine.index_folder_blocking(root.to_str().unwrap(), &|_| {}).unwrap();
        assert_eq!(engine.search(&request("agdakibelge", 20, 0)).unwrap().total, 2);
        let failures = engine.failures(None).unwrap();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].path, key(&root.join("bozuk.docx")));
        assert!(!failures[0].error.contains("zoria-arsiv-okuma"), "{}", failures[0].error);
        let catalog = engine.catalog.lock();
        let hash = |name: &Path| catalog.file(&key(name)).unwrap().unwrap().content_hash;
        assert!(hash(&root.join("sozlesme.docx")).is_some());
        assert_eq!(hash(&root.join("sozlesme.docx")), hash(&root.join("alt").join("kopya.docx")));
        drop(catalog);
        let own = Staging::root().join(std::process::id().to_string());
        assert!(!own.exists(), "the run's copies are removed with it");
    }

    /// A dropped share or a locked file is tried again, and gives up
    /// after the third try with the last error.
    #[test]
    fn passing_read_errors_are_tried_again() {
        let cancel = AtomicBool::new(false);
        #[cfg(windows)]
        let code = 64;
        #[cfg(not(windows))]
        let code = 110;
        let mut tries = 0;
        let result = with_retries(&cancel, || {
            tries += 1;
            if tries < 2 { Err(std::io::Error::from_raw_os_error(code).into()) } else { Ok(tries) }
        });
        assert_eq!(result.unwrap(), 2);
        let mut tries = 0;
        let result: Result<()> = with_retries(&cancel, || {
            tries += 1;
            Err(anyhow::Error::from(std::io::Error::from_raw_os_error(code)).context("Cannot open"))
        });
        assert_eq!(tries, 3);
        assert_eq!(transient_error(&result.unwrap_err()), Some("network"));
        // Other errors are not retried.
        let mut tries = 0;
        let _: Result<()> = with_retries(&cancel, || {
            tries += 1;
            Err(std::io::Error::from(std::io::ErrorKind::InvalidData).into())
        });
        assert_eq!(tries, 1);
    }

    /// A file that failed with a passing error is read again by the next
    /// scan; any other failure waits for the file to change.
    #[test]
    fn network_failures_are_retried_by_the_next_scan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("not.txt");
        std::fs::write(&file, "yenidenokunan notu").unwrap();
        let engine = test_engine(&dir.path().join("data"));
        *engine.watcher.lock() = None;
        let id = engine.index_folder_blocking(root.to_str().unwrap(), &|_| {}).unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let (size, modified, fraction) = file_times(&meta).unwrap();
        #[cfg(windows)]
        let error = "Cannot open: Belirtilen ağ adı artık kullanılamıyor. (os error 64)";
        #[cfg(not(windows))]
        let error = "Cannot open: Connection timed out (os error 110)";
        {
            let catalog = engine.catalog.lock();
            catalog.record_failure(id, &key(&file), size, modified, fraction, error, now()).unwrap();
            assert!(!catalog.is_current(&key(&file), size, modified, fraction, "tur").unwrap());
            catalog.record_failure(id, &key(&file), size, modified, fraction, "Cannot open PDF: damaged", now()).unwrap();
            assert!(catalog.is_current(&key(&file), size, modified, fraction, "tur").unwrap());
            catalog.record_failure(id, &key(&file), size, modified, fraction, error, now()).unwrap();
        }
        engine.index_folder_blocking(root.to_str().unwrap(), &|_| {}).unwrap();
        assert_eq!(engine.search(&request("yenidenokunan", 20, 0)).unwrap().total, 1);
        assert!(engine.failures(None).unwrap().is_empty());
    }

    /// While the folders are listed, the run reports how many files it
    /// found and how many of them it will read.
    #[test]
    fn listing_counts_found_and_queued_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        std::fs::create_dir_all(root.join("a").join("b")).unwrap();
        for (i, path) in [root.join("1.txt"), root.join("a").join("2.txt"), root.join("a").join("b").join("3.txt")].iter().enumerate() {
            std::fs::write(path, format!("liste notu {i}")).unwrap();
        }
        let engine = test_engine(&dir.path().join("data"));
        *engine.watcher.lock() = None;
        let seen = Mutex::new(Vec::new());
        engine.index_folder_blocking(root.to_str().unwrap(), &|p| seen.lock().push((p.phase.clone(), p.found, p.queued))).unwrap();
        let progress = engine.progress();
        assert_eq!((progress.found, progress.queued), (3, 3), "{progress:?}");
        // A rescan finds the same files and queues none.
        engine.index_folder_blocking(root.to_str().unwrap(), &|_| {}).unwrap();
        let progress = engine.progress();
        assert_eq!((progress.found, progress.queued), (3, 0), "{progress:?}");
    }

    /// An empty file is an empty document, never an unreadable one.
    #[test]
    fn empty_files_index_and_file_names_are_searchable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arşiv عربي");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("Yeni Microsoft Word Belgesi.docx"), b"").unwrap();
        std::fs::write(root.join("Şirket Notları.txt"), b"").unwrap();
        std::fs::write(root.join("kira.txt"), "kira bedeli ödendi").unwrap();
        std::fs::write(root.join("not.txt"), "belge notları burada").unwrap();
        let engine = test_engine(&dir.path().join("data"));
        engine.add_folder(&key(&root), None).unwrap();
        flush(&engine);
        assert!(engine.failures(None).unwrap().is_empty(), "{:?}", engine.failures(None).unwrap());

        let response = engine.search(&request("microsoft word", 10, 0)).unwrap();
        assert_eq!(response.total, 1);
        assert_eq!(response.hits[0].path, key(&root.join("Yeni Microsoft Word Belgesi.docx")));
        assert!(response.hits[0].name_only);

        // Folded: "notlari" finds "Notları"; name matches come first.
        let response = engine.search(&request("notlari", 10, 0)).unwrap();
        let found: Vec<(String, bool)> = response.hits.iter().map(|h| (h.path.clone(), h.name_only)).collect();
        assert_eq!(
            found,
            [(key(&root.join("Şirket Notları.txt")), true), (key(&root.join("not.txt")), false)]
        );
        assert_eq!(response.total, 2);
        // Paging keeps the order.
        let second = engine.search(&request("notlari", 1, 1)).unwrap();
        assert_eq!(second.hits[0].path, key(&root.join("not.txt")));
        assert_eq!(second.total, 2);
        // A file that matches by content is never listed twice.
        let response = engine.search(&request("kira", 10, 0)).unwrap();
        assert_eq!(response.total, 1);
        assert!(!response.hits[0].name_only);
        // Kind filter applies to name matches too.
        let mut filtered = request("microsoft", 10, 0);
        filtered.kinds = vec![FileKind::Text];
        assert_eq!(engine.search(&filtered).unwrap().total, 0);
        // A quoted phrase is content-only.
        assert_eq!(engine.search(&request("\"microsoft word\"", 10, 0)).unwrap().total, 0);
    }

    /// A failure recorded by an older extractor is retried by the next scan,
    /// and "Tekrar dene" re-reads failures right away.
    #[test]
    fn old_failures_are_retried_and_retry_rereads_now() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("c.docx"), b"not a document").unwrap();
        let engine = test_engine(&dir.path().join("data"));
        let folder = engine.add_folder(&key(&root), None).unwrap();
        flush(&engine);
        let failures = engine.failures(None).unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].reason, "damaged");
        let first_at = failures[0].at;

        // Fixed on disk with the same size and time is still a failure for
        // this generation: a plain rescan does not touch it…
        engine.reindex(Some(folder.id)).unwrap();
        flush(&engine);
        assert_eq!(engine.failures(None).unwrap()[0].at, first_at);
        // …an older generation's failure is retried by the scan.
        engine.catalog.lock().db_for_tests().execute("UPDATE failures SET version=0, at=0", []).unwrap();
        engine.reindex(Some(folder.id)).unwrap();
        flush(&engine);
        assert_ne!(engine.failures(None).unwrap()[0].at, 0, "re-read by the scan");

        // Retry: re-read now; a file that now reads leaves the list.
        write_docx(&root.join("c.docx"), "artık okunuyor");
        assert_eq!(engine.retry_failures(None).unwrap(), 1);
        flush(&engine);
        assert!(engine.failures(None).unwrap().is_empty(), "{:?}", engine.failures(None).unwrap());
    }

    #[test]
    fn reading_a_file_is_not_a_change() {
        use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind, RenameMode};
        use notify::EventKind;
        assert!(!may_change_content(&EventKind::Access(AccessKind::Open(AccessMode::Any))));
        assert!(!may_change_content(&EventKind::Access(AccessKind::Read)));
        assert!(!may_change_content(&EventKind::Access(AccessKind::Close(AccessMode::Read))));
        assert!(may_change_content(&EventKind::Access(AccessKind::Close(AccessMode::Write))));
        assert!(may_change_content(&EventKind::Create(CreateKind::File)));
        assert!(may_change_content(&EventKind::Modify(ModifyKind::Name(RenameMode::Both))));
        assert!(may_change_content(&EventKind::Remove(RemoveKind::Folder)));
        assert!(may_change_content(&EventKind::Any));
    }

    /// Waits until every job queued so far has run (or was dropped by a cancel).
    fn flush(engine: &Engine) {
        let (done, wait) = channel();
        engine.jobs.send(Job::Barrier(done)).unwrap();
        let _ = wait.recv_timeout(Duration::from_secs(60));
    }

    fn error_code(error: anyhow::Error) -> Option<&'static str> {
        error.downcast_ref::<EngineError>().map(EngineError::code)
    }

    #[test]
    fn folder_kind_selection_drives_scans_the_watcher_and_removals() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        std::fs::create_dir_all(root.join("alt")).unwrap();
        write_docx(&root.join("a.docx"), "kira sozlesmesi");
        std::fs::write(root.join("alt").join("b.txt"), "kira notu").unwrap();
        std::fs::write(root.join("c.xlsx"), b"not a workbook").unwrap();
        let engine = test_engine(&dir.path().join("data"));

        let folder = engine.add_folder(&key(&root), Some(&[FileKind::Word])).unwrap();
        assert_eq!(folder.kinds, [FileKind::Word]);
        flush(&engine);
        assert_eq!(paths(&engine, "kira"), [key(&root.join("a.docx"))]);
        assert!(engine.failures(None).unwrap().is_empty(), "unselected kinds are not even tried");
        assert_eq!(engine.folders().unwrap()[0].file_count, 1);

        // Swap the selection: Word records go, Excel and text come in.
        let folder = engine.set_folder_kinds(folder.id, &[FileKind::Text, FileKind::Excel]).unwrap();
        assert_eq!(folder.kinds, [FileKind::Excel, FileKind::Text]);
        flush(&engine);
        assert_eq!(paths(&engine, "kira"), [key(&root.join("alt").join("b.txt"))]);
        assert_eq!(error_code(engine.document(&key(&root.join("a.docx")), "").unwrap_err()), Some("not_indexed"));
        let failures = engine.failures(None).unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].path, key(&root.join("c.xlsx")));

        // The watcher follows the selection.
        write_docx(&root.join("alt").join("d.docx"), "kira makbuzu");
        std::fs::write(root.join("e.txt"), "kira makbuzu").unwrap();
        engine.jobs.send(Job::Paths(vec![root.join("alt").join("d.docx"), root.join("e.txt")])).unwrap();
        engine.jobs.send(Job::Paths(vec![root.join("alt")])).unwrap();
        flush(&engine);
        assert_eq!(paths(&engine, "makbuzu"), [key(&root.join("e.txt"))]);
        let info = &engine.folders().unwrap()[0];
        assert_eq!((info.indexed_count, info.failed_count, info.file_count), (2, 1, 3), "watcher adds count as found");
        std::fs::remove_file(root.join("e.txt")).unwrap();
        engine.jobs.send(Job::Paths(vec![root.join("e.txt")])).unwrap();
        flush(&engine);
        assert_eq!(engine.folders().unwrap()[0].file_count, 2, "watcher removals leave the file count");
        std::fs::write(root.join("e.txt"), "kira makbuzu").unwrap();
        engine.jobs.send(Job::Paths(vec![root.join("e.txt")])).unwrap();
        flush(&engine);

        // Dropping a kind also clears its failures.
        engine.set_folder_kinds(folder.id, &[FileKind::Text]).unwrap();
        flush(&engine);
        assert!(engine.failures(None).unwrap().is_empty());
        assert_eq!(engine.folders().unwrap()[0].indexed_count, 2);
        assert_eq!(engine.folders().unwrap()[0].file_count, 2, "purged kinds leave the file count");

        // Records go even while the folder itself is missing.
        let parked = dir.path().join("park");
        std::fs::rename(&root, &parked).unwrap();
        engine.set_folder_kinds(folder.id, &[FileKind::Pdf]).unwrap();
        flush(&engine);
        let info = &engine.folders().unwrap()[0];
        assert!(info.missing);
        assert_eq!((info.indexed_count, info.failed_count), (0, 0));
        assert!(paths(&engine, "kira").is_empty());

        // The selection is kept across restarts.
        std::fs::rename(&parked, &root).unwrap();
        drop(engine);
        let engine = test_engine(&dir.path().join("data"));
        assert_eq!(engine.folders().unwrap()[0].kinds, [FileKind::Pdf]);
        assert!(paths(&engine, "kira").is_empty(), "start-up scan honours the selection");

        assert_eq!(error_code(engine.set_folder_kinds(folder.id, &[]).unwrap_err()), Some("kinds_empty"));
        assert_eq!(error_code(engine.set_folder_kinds(999, &[FileKind::Pdf]).unwrap_err()), Some("folder_missing"));
        let other = dir.path().join("diger");
        std::fs::create_dir_all(&other).unwrap();
        assert_eq!(error_code(engine.add_folder(&key(&other), Some(&[])).unwrap_err()), Some("kinds_empty"));
        assert_eq!(engine.folders().unwrap().len(), 1, "rejected folder was not added");
    }

    #[test]
    fn log_files_are_opt_in_and_toggle_in_and_out_of_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("app.log"), "2026-10-15 INFO fatura 4471923 kesildi").unwrap();
        std::fs::write(root.join("notlar.md"), "# fatura notu").unwrap();
        std::fs::write(root.join("liste.csv"), "no;fatura\n1;kesildi").unwrap();
        let engine = test_engine(&dir.path().join("data"));

        // Default selection (what a new folder gets): plain text in, logs out.
        let folder = engine.add_folder(&key(&root), None).unwrap();
        assert_eq!(folder.kinds, FileKind::DEFAULT);
        flush(&engine);
        assert_eq!(paths(&engine, "fatura"), [key(&root.join("liste.csv")), key(&root.join("notlar.md"))]);
        assert!(paths(&engine, "4471923").is_empty(), "logs are not indexed by default");

        // Turning logs on indexes them ...
        let folder = engine.set_folder_kinds(folder.id, &FileKind::ALL).unwrap();
        assert_eq!(folder.kinds, FileKind::ALL);
        flush(&engine);
        assert_eq!(paths(&engine, "4471923"), [key(&root.join("app.log"))]);
        let hit = engine.search(&request("4471923", 5, 0)).unwrap().hits.remove(0);
        assert_eq!(hit.kind, FileKind::Log);

        // ... and turning them off drops them again.
        engine.set_folder_kinds(folder.id, &FileKind::DEFAULT).unwrap();
        flush(&engine);
        assert!(paths(&engine, "4471923").is_empty());
        assert_eq!(paths(&engine, "fatura").len(), 2);
    }

    /// Fake Tesseract: answers the start-up probe at once; page OCR answers
    /// "taranmis" unless `<dir>/slow` exists, then it hangs (pid logged).
    #[cfg(unix)]
    fn fake_tesseract(dir: &Path) -> OcrConfig {
        use std::os::unix::fs::PermissionsExt;
        let binary = dir.join("tesseract");
        let tsv = "printf 'level\\tpage_num\\tblock_num\\tpar_num\\tline_num\\tword_num\\tleft\\ttop\\twidth\\theight\\tconf\\ttext\\n'";
        std::fs::create_dir_all(dir.join("pids")).unwrap();
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"--version\" ]; then echo 'tesseract 9.9.9'; exit 0; fi\n\
                 cat > \"$0.in.$$\"\n\
                 if cmp -s \"$0.in.$$\" '{probe}'; then rm -f \"$0.in.$$\"; {tsv}; printf '5\\t1\\t1\\t1\\t1\\t1\\t0\\t0\\t9\\t9\\t90\\t2026\\n'; exit 0; fi\n\
                 rm -f \"$0.in.$$\"\n\
                 if [ -e '{dir}/slow' ]; then touch '{dir}/pids/'$$; exec sleep 30; fi\n\
                 {tsv}; printf '5\\t1\\t1\\t1\\t1\\t1\\t0\\t0\\t9\\t9\\t90\\ttaranmis\\n'\n",
                dir = dir.display(),
                probe = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/ocr-probe.png").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("tur.traineddata"), b"model").unwrap();
        OcrConfig { binary, tessdata: dir.to_path_buf(), language: "tur".into(), timeout: Duration::from_secs(60), threads: 1 }
    }

    #[cfg(unix)]
    fn wait_for(what: &str, condition: impl Fn() -> bool) {
        let started = Instant::now();
        while !condition() {
            assert!(started.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Engine with a fake Tesseract that "recognises" `dil<language>`
    /// (`+` written as `x`) and logs every page it reads, so a test sees
    /// which language read a scan and how often OCR ran.
    #[cfg(unix)]
    fn language_echo_engine(data: &Path, tools: &Path, models: &[&str]) -> Arc<Engine> {
        use std::os::unix::fs::PermissionsExt;
        let binary = tools.join("tesseract");
        let tsv = "printf 'level\\tpage_num\\tblock_num\\tpar_num\\tline_num\\tword_num\\tleft\\ttop\\twidth\\theight\\tconf\\ttext\\n'";
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"--version\" ]; then echo 'tesseract 9.9.9'; exit 0; fi\n\
                 lang=; prev=; for a in \"$@\"; do if [ \"$prev\" = \"-l\" ]; then lang=$a; fi; prev=$a; done\n\
                 cat > \"$0.in.$$\"\n\
                 if cmp -s \"$0.in.$$\" '{probe}'; then rm -f \"$0.in.$$\"; {tsv}; printf '5\\t1\\t1\\t1\\t1\\t1\\t0\\t0\\t9\\t9\\t90\\t2026\\n'; exit 0; fi\n\
                 rm -f \"$0.in.$$\"\n\
                 echo \"$lang\" >> '{log}'\n\
                 {tsv}; printf '5\\t1\\t1\\t1\\t1\\t1\\t0\\t0\\t9\\t9\\t90\\tdil%s\\n' \"$(echo \"$lang\" | tr + x)\"\n",
                log = tools.join("calls.log").display(),
                probe = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/ocr-probe.png").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        for model in models {
            std::fs::write(tools.join(format!("{model}.traineddata")), b"model").unwrap();
        }
        let engine = Engine::open(
            EnginePaths {
                data_dir: data.to_path_buf(),
                pdfium_dir: data.join("no-pdfium"),
                ocr: OcrConfig {
                    binary,
                    tessdata: tools.to_path_buf(),
                    language: "tur".into(),
                    timeout: Duration::from_secs(60),
                    threads: 1,
                },
                ocr_jobs: 1,
                deskew: false,
                embed: None,
            },
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
        .unwrap();
        engine.wait_ready();
        engine
    }

    /// The document language decides how scans are read: switching it reads
    /// every scan again with the new language (typed files are not touched),
    /// the choice survives a restart, and a language without its model is
    /// refused.
    #[cfg(unix)]
    #[test]
    fn changing_the_document_language_reads_scans_again_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        let tools = dir.path().join("ocr");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        let scan = root.join("tarama.png");
        image::GrayImage::from_pixel(32, 32, image::Luma([200])).save(&scan).unwrap();
        write_docx(&root.join("not.docx"), "yazili belge");
        let calls = || std::fs::read_to_string(tools.join("calls.log")).unwrap_or_default().lines().count();
        let text = |engine: &Engine| engine.catalog.lock().pages(&key(&scan)).unwrap()[0].text.trim().to_string();

        let engine = language_echo_engine(&dir.path().join("data"), &tools, &["tur", "eng"]);
        engine.add_folder(&key(&root), None).unwrap();
        flush(&engine);
        assert_eq!(text(&engine), "diltur");
        assert_eq!(calls(), 1);
        let info = engine.ocr_language().unwrap();
        assert_eq!(info.language, "tur");
        assert_eq!(info.available, ["tur", "eng", "tur+eng"]);
        assert_eq!(info.pending_rereads, 0);

        let info = engine.set_ocr_language("tur+eng").unwrap();
        assert_eq!((info.language.as_str(), info.pending_rereads), ("tur+eng", 1));
        flush(&engine);
        assert_eq!(text(&engine), "dilturxeng");
        assert_eq!(paths(&engine, "dilturxeng"), [key(&scan)]);
        assert_eq!(engine.ocr_language().unwrap().pending_rereads, 0);
        assert_eq!(calls(), 2, "only the scan is read again");
        assert_eq!(paths(&engine, "yazili"), [key(&root.join("not.docx"))]);

        // Picking the current language again reads nothing.
        engine.set_ocr_language("tur+eng").unwrap();
        flush(&engine);
        assert_eq!(calls(), 2);

        let refused = engine.set_ocr_language("deu").unwrap_err();
        assert_eq!(error_code(refused), Some("ocr_language_unavailable"));

        drop(engine);
        let engine = language_echo_engine(&dir.path().join("data"), &tools, &["tur", "eng"]);
        flush(&engine);
        assert_eq!(engine.ocr_language().unwrap().language, "tur+eng", "kept across restarts");
        assert_eq!(calls(), 2, "a restart reads nothing again");

        // A saved language whose model went missing falls back to the
        // configured one (and its scans are read again with it).
        drop(engine);
        std::fs::remove_file(tools.join("eng.traineddata")).unwrap();
        let engine = language_echo_engine(&dir.path().join("data"), &tools, &["tur"]);
        flush(&engine);
        let info = engine.ocr_language().unwrap();
        assert_eq!((info.language.as_str(), info.available.as_slice()), ("tur", ["tur".to_string()].as_slice()));
        assert_eq!(text(&engine), "diltur");
        assert_eq!(engine.set_ocr_language("eng").map_err(error_code).unwrap_err(), Some("ocr_language_unavailable"));
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_a_scan_keeps_finished_files_and_a_rescan_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        let tools = dir.path().join("ocr");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        write_docx(&root.join("kira.docx"), "kira sozlesmesi");
        let progress_log: Arc<Mutex<Vec<IndexProgress>>> = Arc::default();
        let log = progress_log.clone();
        let engine = Engine::open(
            EnginePaths {
                data_dir: dir.path().join("data"),
                pdfium_dir: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/pdfium"),
                ocr: fake_tesseract(&tools),
                ocr_jobs: 2,
                deskew: false,
                embed: None,
            },
            Arc::new(move |p: &IndexProgress| log.lock().push(p.clone())),
            Arc::new(|_| {}),
        )
        .unwrap();
        engine.wait_ready();
        assert!(!engine.cancel_indexing(), "nothing to cancel while idle");
        let folder = engine.add_folder(&key(&root), None).unwrap();
        flush(&engine);
        assert_eq!(paths(&engine, "kira").len(), 1);
        // This test queues every scan itself; a watcher batch for the files
        // written below would land between its steps.
        *engine.watcher.lock() = None;

        // Four scans whose OCR hangs, plus a queued scan of another folder.
        std::fs::write(tools.join("slow"), b"").unwrap();
        for i in 0..4u8 {
            image::GrayImage::from_pixel(32, 32, image::Luma([200 + i])).save(root.join(format!("tarama-{i}.png"))).unwrap();
        }
        engine.reindex(Some(folder.id)).unwrap();
        wait_for("OCR to start", || std::fs::read_dir(tools.join("pids")).unwrap().count() == 2);
        engine.jobs.send(Job::All).unwrap();
        assert_eq!(engine.progress().phase, IndexPhase::Indexing);

        let started = Instant::now();
        assert!(engine.cancel_indexing());
        assert!(engine.progress().cancelling);
        flush(&engine);
        wait_for("the run to stop", || engine.progress().phase == IndexPhase::Idle && !engine.progress().cancelling);
        assert!(started.elapsed() < Duration::from_secs(10), "OCR was waited for, not killed: {:?}", started.elapsed());
        let progress = engine.progress();
        assert!(progress.cancelled, "{progress:?}");
        assert_eq!((progress.done, progress.failed), (0, 0), "no scan counted as processed");
        assert!(progress_log.lock().iter().any(|p| p.cancelling), "the UI saw the cancel in progress");
        for pid in std::fs::read_dir(tools.join("pids")).unwrap() {
            let pid = pid.unwrap().file_name();
            assert!(!Path::new("/proc").join(&pid).exists(), "tesseract {pid:?} still running");
        }
        // Nothing half-done was written: not indexed, not recorded as failed.
        assert!(engine.failures(None).unwrap().is_empty(), "{:?}", engine.failures(None).unwrap());
        for i in 0..4 {
            let scan = key(&root.join(format!("tarama-{i}.png")));
            assert_eq!(error_code(engine.document(&scan, "").unwrap_err()), Some("not_indexed"));
        }
        // What was indexed before stays searchable; the queued scan was dropped.
        assert_eq!(paths(&engine, "kira"), [key(&root.join("kira.docx"))]);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(engine.progress().phase, IndexPhase::Idle, "queued scan must not start after a cancel");

        // Resume: only the unfinished files are queued.
        std::fs::remove_file(tools.join("slow")).unwrap();
        progress_log.lock().clear();
        engine.reindex(Some(folder.id)).unwrap();
        flush(&engine);
        let progress = engine.progress();
        assert!(!progress.cancelled);
        assert_eq!((progress.total, progress.done, progress.failed), (4, 4, 0));
        assert_eq!(paths(&engine, "taranmis").len(), 4);
        assert_eq!(paths(&engine, "kira").len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn removing_a_folder_mid_scan_lets_the_other_folders_finish() {
        // Removing one folder cancels the running scan (it may be reading
        // that folder); the other folders' scan must carry on by itself
        // instead of being left "Durduruldu".
        let dir = tempfile::tempdir().unwrap();
        let keep = dir.path().join("kalan");
        let gone = dir.path().join("silinen");
        let tools = dir.path().join("ocr");
        for d in [&keep, &gone, &tools] {
            std::fs::create_dir_all(d).unwrap();
        }
        write_docx(&gone.join("eski.docx"), "eski kayit");
        let engine = Engine::open(
            EnginePaths {
                data_dir: dir.path().join("data"),
                pdfium_dir: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/pdfium"),
                ocr: fake_tesseract(&tools),
                ocr_jobs: 2,
                deskew: false,
                embed: None,
            },
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
        .unwrap();
        engine.wait_ready();
        let removed = engine.add_folder(&key(&gone), None).unwrap();
        flush(&engine);
        assert_eq!(paths(&engine, "eski").len(), 1);

        // A slow scan of the other folder is running when the removal comes.
        std::fs::write(tools.join("slow"), b"").unwrap();
        for i in 0..3u8 {
            image::GrayImage::from_pixel(32, 32, image::Luma([200 + i])).save(keep.join(format!("tarama-{i}.png"))).unwrap();
        }
        let kept = engine.add_folder(&key(&keep), None).unwrap();
        wait_for("OCR to start", || std::fs::read_dir(tools.join("pids")).unwrap().count() > 0);
        std::fs::remove_file(tools.join("slow")).unwrap();

        let started = Instant::now();
        engine.remove_folder(removed.id).unwrap();
        assert!(started.elapsed() < Duration::from_secs(10), "removal waited {:?}", started.elapsed());
        assert!(paths(&engine, "eski").is_empty());

        wait_for("the kept folder to finish", || {
            let p = engine.progress();
            p.phase == IndexPhase::Idle && !p.cancelling && paths(&engine, "taranmis").len() == 3
        });
        let progress = engine.progress();
        assert!(!progress.cancelled, "{progress:?}");
        let folders = engine.folders().unwrap();
        assert_eq!(folders.iter().map(|f| f.id).collect::<Vec<_>>(), [kept.id]);
        assert_eq!(folders[0].indexed_count, 3);
    }

    #[cfg(unix)]
    #[test]
    fn a_cancelled_scan_reports_cancelled_and_starts_no_embedding_run() {
        // Regression: after "İptal" the worker loop saw
        // `Ok(())`, so a fresh Embedding run (the unembedded-file backfill)
        // started on its own. The scan must report `Cancelled` and the
        // backfill must refuse to run while the flag is set.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        let tools = dir.path().join("ocr");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(tools.join("slow"), b"").unwrap();
        for i in 0..4u8 {
            image::GrayImage::from_pixel(32, 32, image::Luma([200 + i])).save(root.join(format!("tarama-{i}.png"))).unwrap();
        }
        let engine = Engine::open(
            EnginePaths {
                data_dir: dir.path().join("data"),
                pdfium_dir: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/pdfium"),
                ocr: fake_tesseract(&tools),
                ocr_jobs: 2,
                deskew: false,
                embed: None,
            },
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
        .unwrap();
        engine.wait_ready();
        let folder = engine.add_folder(&key(&root), None).unwrap();
        engine.reindex(Some(folder.id)).unwrap();
        wait_for("OCR to start", || std::fs::read_dir(tools.join("pids")).unwrap().count() >= 1);
        assert!(engine.cancel_indexing());
        wait_for("the run to stop", || engine.progress().phase == IndexPhase::Idle && !engine.progress().cancelling);
        assert!(engine.progress().cancelled);
        // The scan reported `Cancelled` to the worker: no Embedding phase
        // started afterwards and the run stays Idle.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(engine.progress().phase, IndexPhase::Idle, "no embedding run after a cancel");
        // The gate is inside `backfill_embeddings` too: a flag still set
        // (cancel landing between jobs) refuses the pass outright.
        let worker = engine.detached_worker();
        engine.cancel.store(true, Ordering::SeqCst);
        let result = worker.backfill_embeddings(None);
        engine.cancel.store(false, Ordering::SeqCst);
        assert!(result.as_ref().is_err_and(crate::ocr::is_cancelled), "{result:?}");
    }

    fn unit_vectors(batch: usize) -> Vec<Vec<f32>> {
        let mut vector = vec![0.0f32; 768];
        vector[0] = 1.0;
        vec![vector; batch]
    }

    /// Regression (2026-10-15): "İptal" during the semantic pass
    /// turned the cancelled embed into an empty chunk list
    /// (`unwrap_or_default`) and stored every file with embedded=1 and no
    /// chunks — the backfill never saw them again and the run reported
    /// `cancelled:false`. A cancelled embed must keep the file's text
    /// (keyword search) at embedded=0, stop the scan at the next file, report
    /// the run cancelled, and the next scan + backfill must embed the rest.
    #[test]
    fn a_cancelled_embed_keeps_files_unembedded_and_reports_the_run_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        std::fs::create_dir_all(&root).unwrap();
        let files: Vec<PathBuf> = (0..12).map(|i| root.join(format!("not-{i:02}.txt"))).collect();
        for (i, file) in files.iter().enumerate() {
            std::fs::write(file, format!("kira notu {i} benzersiz satir {i} odeme bilgisi")).unwrap();
        }
        let engine = test_engine(&dir.path().join("data"));
        *engine.watcher.lock() = None;
        let cancel = engine.cancel.clone();
        // The first model run lands the cancel ("İptal" while a batch runs).
        let cancelling = Arc::new(Embedder::fake({
            let cancel = cancel.clone();
            move |batch| {
                cancel.store(true, Ordering::SeqCst);
                Ok(unit_vectors(batch))
            }
        }));
        let worker = Worker { embedder: Some(cancelling), ..engine.detached_worker() };
        let _scan = engine.scan.lock();
        let id = engine.ensure_folder(&key(&root)).unwrap();
        // The scan only reads text: every file is stored, none embedded.
        worker.scan_folders(&[(id, key(&root))], None).unwrap();
        let progress = engine.progress();
        assert_eq!((progress.done, progress.text_done, progress.embed_total), (files.len(), files.len(), 0), "{progress:?}");
        assert_eq!(progress.pending_embed, Some(files.len()), "{progress:?}");
        let result = worker.backfill_embeddings(None);
        assert!(result.as_ref().is_err_and(is_cancelled), "{result:?}");
        {
            let catalog = engine.catalog.lock();
            let pending = catalog.unembedded_paths().unwrap();
            assert!(!pending.is_empty(), "the cancel stops the semantic pass early");
            for file in &files {
                let path = key(file);
                assert!(catalog.file(&path).unwrap().is_some(), "{path}: read text is kept (keyword search)");
                if catalog.chunks(&path).unwrap().is_empty() {
                    assert!(pending.contains(&path), "{path}: a cancelled embed must stay embedded=0");
                }
            }
        }
        worker.settle(&result, None);
        assert!(!cancel.load(Ordering::SeqCst));

        // Resume: the rescan reads the files the cancel skipped, the
        // backfill embeds the ones it left at embedded=0.
        let working = Arc::new(Embedder::fake(|batch| Ok(unit_vectors(batch))));
        let worker = Worker { embedder: Some(working), ..engine.detached_worker() };
        worker.scan_folders(&[(id, key(&root))], None).unwrap();
        let progress = engine.progress();
        assert!(!progress.cancelled);
        assert_eq!(progress.unread, 0);
        assert!(progress.pending_embed.is_some_and(|n| n > 0), "the cancelled files still wait: {progress:?}");
        worker.backfill_embeddings(None).unwrap();
        let progress = engine.progress();
        assert_eq!(progress.embed_done, progress.embed_total, "{progress:?}");
        assert_eq!(progress.pending_embed, Some(0), "{progress:?}");
        let catalog = engine.catalog.lock();
        assert!(catalog.unembedded_paths().unwrap().is_empty());
        for file in &files {
            assert!(!catalog.chunks(&key(file)).unwrap().is_empty(), "{} has no vectors", key(file));
        }
    }

    /// a normal scan counts text read and semantic index
    /// separately; a file without text needs no semantic index; without a
    /// model the second stage stays empty and nothing is "pending".
    #[test]
    fn progress_counts_text_and_semantic_stages_separately() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..3 {
            std::fs::write(root.join(format!("not-{i}.txt")), format!("fatura notu {i} odeme")).unwrap();
        }
        std::fs::write(root.join("bos.txt"), "").unwrap();
        let engine = test_engine(&dir.path().join("data"));
        *engine.watcher.lock() = None;
        let _scan = engine.scan.lock();
        let id = engine.ensure_folder(&key(&root)).unwrap();

        // No model: text only.
        engine.detached_worker().scan_folders(&[(id, key(&root))], None).unwrap();
        let progress = engine.progress();
        assert_eq!((progress.done, progress.text_done, progress.total), (4, 4, 4));
        assert_eq!((progress.embed_done, progress.embed_total, progress.pending_embed), (0, 0, None), "{progress:?}");
        assert!(engine.folders().unwrap().iter().all(|f| f.pending_embed_count == 0));

        // With a model: the scan still only reads text; the 3 text files
        // wait for the semantic pass, which counts them as its own stage.
        for i in 0..3 {
            std::fs::write(root.join(format!("not-{i}.txt")), format!("fatura notu {i} odeme yeni")).unwrap();
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let working = Arc::new(Embedder::fake({
            let progress = engine.progress.clone();
            let calls = calls.clone();
            move |batch| {
                calls.lock().push(progress.lock().phase.clone());
                Ok(unit_vectors(batch))
            }
        }));
        let worker = Worker { embedder: Some(working), ..engine.detached_worker() };
        worker.scan_folders(&[(id, key(&root))], None).unwrap();
        assert!(calls.lock().is_empty(), "no model run during the scan");
        let progress = engine.progress();
        assert_eq!((progress.done, progress.text_done, progress.embed_total), (3, 3, 0), "{progress:?}");
        assert_eq!(progress.pending_embed, Some(3));
        worker.backfill_embeddings(None).unwrap();
        assert!(!calls.lock().is_empty() && calls.lock().iter().all(|phase| *phase == IndexPhase::Embedding));
        let progress = engine.progress();
        assert_eq!((progress.embed_done, progress.embed_total), (3, 3), "{progress:?}");
        assert_eq!(progress.pending_embed, Some(0));
        let json = serde_json::to_value(&progress).unwrap();
        for field in ["textDone", "embedDone", "embedTotal", "unread", "pendingEmbed", "found", "queued"] {
            assert!(json.get(field).is_some(), "{field} missing in {json}");
        }
    }

    /// "Şimdi tamamla": the Embed job runs the backfill for the
    /// files a cancel left at embedded=0 and reports the semantic stage.
    #[test]
    fn the_embed_job_completes_pending_semantic_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("arsiv");
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..4 {
            std::fs::write(root.join(format!("not-{i}.txt")), format!("kira notu {i} benzersiz")).unwrap();
        }
        let engine = test_engine(&dir.path().join("data"));
        *engine.watcher.lock() = None;
        let _scan = engine.scan.lock();
        let id = engine.ensure_folder(&key(&root)).unwrap();
        // Text read, every embed failed: all pending.
        let broken = Arc::new(Embedder::fake(|_| Err(anyhow!("model busy"))));
        let worker = Worker { embedder: Some(broken), ..engine.detached_worker() };
        worker.scan_folders(&[(id, key(&root))], None).unwrap();
        let result = worker.backfill_embeddings(None);
        worker.settle(&result, None);
        let progress = engine.progress();
        assert_eq!((progress.embed_done, progress.embed_total), (0, 4), "{progress:?}");
        assert_eq!(progress.pending_embed, Some(4));
        let working = Arc::new(Embedder::fake(|batch| Ok(unit_vectors(batch))));
        let worker = Worker { embedder: Some(working), ..engine.detached_worker() };
        worker.handle(Job::Embed).unwrap();
        let progress = engine.progress();
        assert_eq!(progress.phase, IndexPhase::Idle);
        assert_eq!((progress.done, progress.total, progress.embed_done, progress.embed_total), (4, 4, 4, 4), "{progress:?}");
        assert_eq!(progress.pending_embed, Some(0));
        assert_eq!(engine.catalog.lock().unembedded_count().unwrap(), 0);
    }

    #[test]
    fn a_discarded_index_is_rebuilt_from_the_catalog_without_re_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("belgeler");
        let data = dir.path().join("data");
        std::fs::create_dir_all(&docs).unwrap();
        let file = docs.join("kira.docx");
        write_docx(&file, "Kira sozlesmesi tablo");
        {
            let engine = test_engine(&data);
            engine.index_folder_blocking(docs.to_str().unwrap(), &|_| {}).unwrap();
            assert_eq!(engine.search(&request("tablo", 10, 0)).unwrap().total, 1);
        }
        // Same size and mtime, different content: only re-extraction would see it.
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        write_docx(&file, "Kira sozlesmesi kalem");
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(modified).unwrap();
        // Simulate an index from an older schema.
        std::fs::remove_file(data.join("index").join("arsiv-schema-version")).unwrap();

        let engine = test_engine(&data);
        assert_eq!(engine.search(&request("tablo", 10, 0)).unwrap().total, 1, "rebuilt from catalog");
        assert!(engine.search(&request("kalem", 10, 0)).is_ok_and(|r| r.total == 0), "file was re-read");
        let view = engine.document(file.to_str().unwrap(), "tablo").unwrap();
        assert_eq!(view.pages[0].highlights.len(), 1);
    }

    #[test]
    fn m3_boolean_parentheses_regex_synonyms_duplicates_and_folder_scope() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let f1 = dir.path().join("hukuk");
        let f2 = dir.path().join("muhasebe");
        std::fs::create_dir_all(&f1).unwrap();
        std::fs::create_dir_all(&f2).unwrap();

        std::fs::write(f1.join("sozlesme-a.txt"), "Kira bedeli 2024 E-1234-5678 kira kira kesin").unwrap();
        std::fs::write(f1.join("taslak-b.txt"), "Depozito 2024 taslak E-9999-0001").unwrap();
        std::fs::write(f2.join("kopya.txt"), "Kira bedeli 2024 E-1234-5678 kira kira kesin").unwrap();
        std::fs::write(f2.join("depozito-c.txt"), "Depozito 2024 onaylandi").unwrap();
        std::fs::write(f2.join("zimmet.txt"), "Personel ayniyat tutanagi hazirlandi").unwrap();

        let engine = test_engine(&data);
        let id1 = engine.index_folder_blocking(f1.to_str().unwrap(), &|_| {}).unwrap();
        let id2 = engine.index_folder_blocking(f2.to_str().unwrap(), &|_| {}).unwrap();

        // 1. Parenthesized Boolean: (kira VEYA depozito) VE 2024 DEĞİL taslak
        let bool_res = engine.search(&request("(kira VEYA depozito) VE 2024 DEĞİL taslak", 20, 0)).unwrap();
        let names: Vec<&str> = bool_res.hits.iter().map(|h| h.file_name.as_str()).collect();
        assert!(names.contains(&"sozlesme-a.txt"), "{names:?}");
        assert!(names.contains(&"depozito-c.txt"), "{names:?}");
        assert!(!names.contains(&"taslak-b.txt"), "{names:?}");
        let hit_a = bool_res.hits.iter().find(|h| h.file_name == "sozlesme-a.txt").unwrap();
        assert!(hit_a.hit_count >= 3, "expected multiple match hits, got {}", hit_a.hit_count);
        assert_eq!(hit_a.matched_pages, 1);

        // 2. Multi-token Regex search + document highlight
        let re_res = engine.search(&request("/E-\\d{4}-\\d{4}/", 20, 0)).unwrap();
        assert_eq!(re_res.total, 3);
        let doc = engine.document(f1.join("sozlesme-a.txt").to_str().unwrap(), "/E-\\d{4}-\\d{4}/").unwrap();
        assert_eq!(doc.pages[0].highlights.len(), 1);

        // 3. Folder scope filter
        let scoped = SearchRequest { folder_id: Some(id1), ..request("2024", 20, 0) };
        let scoped_res = engine.search(&scoped).unwrap();
        assert_eq!(scoped_res.total, 2);
        assert!(scoped_res.hits.iter().all(|h| h.path.contains("hukuk")));

        let scoped2 = SearchRequest { folder_id: Some(id2), ..request("2024", 20, 0) };
        assert_eq!(engine.search(&scoped2).unwrap().total, 2);

        // 4. Custom institution synonyms (`zimmet = ayniyat`)
        engine.set_custom_synonyms("zimmet = ayniyat, demirbas").unwrap();
        let syn_res = engine.search(&request("zimmet&", 20, 0)).unwrap();
        assert!(syn_res.hits.iter().any(|h| h.file_name == "zimmet.txt"), "{:?}", syn_res.hits);
        engine.set_custom_synonyms("").unwrap();

        // 5. Duplicate detection
        let dups = engine.duplicates().unwrap();
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].paths.len(), 2);

        // 6. Office image OCR setting persists
        assert!(engine.office_image_ocr());
        assert!(!engine.set_office_image_ocr(false).unwrap());
        assert!(!engine.office_image_ocr());
    }

    #[test]
    fn m4_reranker_and_llm_settings_stay_inert_until_configured() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let engine = test_engine(&data);

        let r0 = engine.rerank_status();
        assert!(!r0.configured && !r0.enabled && !r0.ready);
        let l0 = engine.llm_status();
        assert!(!l0.configured && !l0.ready && !l0.running);

        let r1 = engine.set_reranker(Some(dir.path().to_str().unwrap()), true).unwrap();
        assert!(r1.configured && r1.enabled && !r1.ready);
        let l1 = engine
            .set_llm_config(LlmConfig {
                server_path: Some(dir.path().join("missing-llama.exe").to_string_lossy().into_owned()),
                model_path: Some(dir.path().join("missing.gguf").to_string_lossy().into_owned()),
            })
            .unwrap();
        assert!(l1.configured && !l1.ready && !l1.running);

        // Clearing returns both to zero-overhead unconfigured state.
        let r2 = engine.set_reranker(None, false).unwrap();
        assert!(!r2.configured && !r2.enabled);
        let l2 = engine.set_llm_config(LlmConfig::default()).unwrap();
        assert!(!l2.configured && !l2.ready);
    }

    #[test]
    fn shared_index_dir_files_are_rejected_by_allowed_child_path() {
        let root = Path::new("/tmp/share");
        let manifest = root.join(crate::sync::SHARED_INDEX_DIR).join("manifest.json");
        assert!(!allowed_child_path(root, &manifest).unwrap());
        let normal = root.join("belge.txt");
        assert!(allowed_child_path(root, &normal).unwrap());
    }

    /// Live hardware benchmark/smoke test for real ONNX reranker + real GGUF LLM
    /// (run on local hardware with `--ignored --nocapture` and env vars set).
    #[test]
    #[ignore]
    fn live_ai_reranker_and_llm_smoke() {
        let ort_dir = PathBuf::from(std::env::var("ARSIV_LIVE_ORT_DIR").expect("ARSIV_LIVE_ORT_DIR"));
        let rerank_dir = std::env::var("ARSIV_LIVE_RERANKER_DIR").expect("ARSIV_LIVE_RERANKER_DIR");
        let llm_server = std::env::var("ARSIV_LIVE_LLM_SERVER").expect("ARSIV_LIVE_LLM_SERVER");
        let llm_model = std::env::var("ARSIV_LIVE_LLM_MODEL").expect("ARSIV_LIVE_LLM_MODEL");

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(&docs).unwrap();

        let p_kira = docs.join("Kira_Sozlesmesi_2024.txt");
        let p_ihale = docs.join("Ihale_Sartnamesi_2024.txt");
        let p_genelge = docs.join("Arsiv_Genelgesi_2024.txt");
        std::fs::write(
            &p_kira,
            "KİRA SÖZLEŞMESİ\nTaraflar: Ankara Çankaya Belediyesi ile Anadolu Teknoloji A.Ş.\nTarih: 15.03.2024\nMadde 1: Aylık kira bedeli 42.500 TL olup her ayın 5. iş gününde ödenir.\nMadde 2: Depozito tutarı 85.000 TL'dir. Erken fesih halinde 60 gün önceden yazılı bildirim zorunludur.\n",
        )
        .unwrap();
        std::fs::write(
            &p_ihale,
            "İHALE TEKNİK ŞARTNAMESİ\nKonu: Kurum sunucu odası kesintisiz güç kaynağı alımı.\nTarih: 22.05.2024\nTahmini bedel: 1.250.000 TL. Teslim süresi sözleşme imzasından itibaren 45 takvim günüdür.\n",
        )
        .unwrap();
        std::fs::write(
            &p_genelge,
            "KURUM ARŞİV GENELGESİ 2024/12\nTarih: 02.01.2024\nTüm resmi yazışmalar dijital ortamda saklanacak ve yılda bir kez yedeklenecektir. Gizli evraklar dış ağa aktarılamaz.\n",
        )
        .unwrap();

        let engine = Engine::open(
            EnginePaths {
                data_dir: data,
                pdfium_dir: dir.path().join("no-pdfium"),
                ocr: OcrConfig {
                    binary: dir.path().join("no-tesseract"),
                    tessdata: dir.path().join("no-tessdata"),
                    language: "tur".into(),
                    timeout: Duration::from_secs(10),
                    threads: 1,
                },
                ocr_jobs: 1,
                deskew: false,
                embed: Some(EmbedConfig {
                    runtime: ort_dir,
                    models: dir.path().join("no-embed-models"),
                }),
            },
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
        .unwrap();
        engine.index_folder_blocking(docs.to_str().unwrap(), &|_| {}).unwrap();

        // 1. Real ONNX Cross-Encoder Reranker (`bge-reranker-v2-m3`)
        let t0 = Instant::now();
        let r_status = engine.set_reranker(Some(&rerank_dir), true).unwrap();
        eprintln!("RERANK_STATUS ({:.0} ms): {:?}", t0.elapsed().as_millis(), r_status);
        assert!(r_status.ready, "reranker failed: {r_status:?}");

        let t1 = Instant::now();
        let reranked = engine
            .search(&request("erken fesih bildirim suresi kac gun", 10, 0))
            .unwrap();
        eprintln!(
            "RERANK_SEARCH ({:.0} ms): {:?}",
            t1.elapsed().as_millis(),
            reranked.hits.iter().map(|h| &h.file_name).collect::<Vec<_>>()
        );
        assert_eq!(reranked.hits[0].file_name, "Kira_Sozlesmesi_2024.txt");

        // 2. Real Local 1.5B GGUF LLM (`ufakzeka-2-Q4_K_M.gguf` via `llama-server.exe`, CPU-only)
        let l_status = engine
            .set_llm_config(LlmConfig {
                server_path: Some(llm_server),
                model_path: Some(llm_model),
            })
            .unwrap();
        eprintln!("LLM_STATUS: {:?}", l_status);
        assert!(l_status.ready, "llm failed: {l_status:?}");

        let sum = engine.summarize_document(p_kira.to_str().unwrap(), "tr").unwrap();
        eprintln!("LLM_SUMMARY ({} ms):\n{}\n", sum.took_ms, sum.text);
        assert!(!sum.text.is_empty());

        let qa_ok = engine
            .ask_documents(
                &[p_kira.to_string_lossy().into_owned(), p_ihale.to_string_lossy().into_owned()],
                "Kira sözleşmesinde depozito tutarı kaç TL ve erken fesih bildirimi kaç gün önceden yapılmalı?",
                "tr",
            )
            .unwrap();
        eprintln!("LLM_QA_GROUNDED ({} ms, not_found={}):\n{}\n", qa_ok.took_ms, qa_ok.not_found, qa_ok.text);
        assert!(!qa_ok.not_found);
        assert!(qa_ok.text.contains("85.000") || qa_ok.text.contains("85000") || qa_ok.text.contains("60"), "{}", qa_ok.text);

        let qa_refuse = engine
            .ask_documents(
                &[p_kira.to_string_lossy().into_owned(), p_ihale.to_string_lossy().into_owned()],
                "Şirket aracının plaka numarası nedir?",
                "tr",
            )
            .unwrap();
        eprintln!("LLM_QA_REFUSAL ({} ms, not_found={}):\n{}\n", qa_refuse.took_ms, qa_refuse.not_found, qa_refuse.text);

        let tr_q = engine
            .translate_natural_query("2024 yılında muhasebeden gelen kira PDF dosyaları")
            .unwrap();
        eprintln!("LLM_QUERY_TRANSLATE ({} ms): {:?}\n", tr_q.took_ms, tr_q.query);
        assert!(!tr_q.query.is_empty());

        engine.stop_llm();
    }
}

/// Eval diagnostics: the raw candidate lists hybrid fusion sees, so ranking
/// rules can be swept offline (`arsiv-eval dump`). Not used by the app.
#[derive(Clone, Debug, Serialize)]
pub struct DebugCandidate {
    pub path: String,
    pub page: usize,
    pub score: f32,
    /// Query terms (index tokens) matched on this page, by term index.
    pub matched_terms: Vec<usize>,
    /// Vector side only: the file's top chunk cosines `(page, score)` —
    /// whether one window matched or several agree (diagnostics).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<(usize, f32)>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DebugCandidates {
    pub terms: Vec<String>,
    /// Files each query term matches on its own (document frequency).
    pub term_files: Vec<usize>,
    pub total_files: usize,
    pub bm25: Vec<DebugCandidate>,
    /// Vector side at the configured dim, cosine floor ignored.
    pub vectors: Vec<DebugCandidate>,
}

impl Engine {
    /// Exact query embedding for cross-process diagnostics. Uses the same
    /// embedder and quote cleanup as `search`, without loading ORT twice.
    pub fn debug_query_vector(&self, query: &str) -> Result<Vec<f32>> {
        let embedder = self.embedder.as_ref().ok_or_else(|| EngineError::new("semantic_unavailable", "No embedding model is bundled"))?;
        let text = query.replace(['"', '“', '”'], " ");
        embedder.embed_query(text.trim())
    }

    pub fn debug_candidates(&self, query: &str, depth: usize) -> Result<DebugCandidates> {
        let filter = SearchFilter { kinds: &[], modified_after: None, modified_before: None, extra: &[] };
        let terms = query_terms(query);
        let options = self.index.options();
        let results = self.index.search_counted(query, &filter, depth)?;
        let term_files = terms
            .iter()
            .map(|t| self.index.count_files(t, &filter).unwrap_or(0))
            .collect();
        let matchers: Vec<Matcher> = terms.iter().map(|t| Matcher::new(std::slice::from_ref(t), &options)).collect();
        let catalog = self.catalog.lock();
        let matched = |path: &str, page: usize| -> Vec<usize> {
            match catalog.page_text(path, page) {
                Ok(Some(text)) => (0..matchers.len()).filter(|&i| !matchers[i].ranges(&text).is_empty()).collect(),
                _ => Vec::new(),
            }
        };
        let bm25 = results
            .hits
            .iter()
            .map(|h| DebugCandidate { path: h.path.clone(), page: h.page, score: h.score, matched_terms: matched(&h.path, h.page), chunks: Vec::new() })
            .collect();
        let mut hybrid = *self.hybrid.read();
        hybrid.min_cosine = -1.0;
        hybrid.candidates = depth;
        let vectors = match &self.embedder {
            Some(embedder) if !self.vectors.is_empty() => {
                let text = query.replace(['"', '“', '”'], " ");
                match embedder.embed_query(text.trim()) {
                    Ok(q) => {
                        let chunks = self.vectors.search_chunks(&q, &filter, &hybrid, 4);
                        self.vectors
                            .search(&q, &filter, &hybrid)
                            .into_iter()
                            .map(|h| DebugCandidate {
                                path: h.path.clone(),
                                page: h.page,
                                score: h.score,
                                matched_terms: Vec::new(),
                                chunks: chunks.get(&h.path).cloned().unwrap_or_default(),
                            })
                            .collect()
                    }
                    Err(_) => Vec::new(),
                }
            }
            _ => Vec::new(),
        };
        Ok(DebugCandidates { terms, term_files, total_files: results.total_files, bm25, vectors })
    }
}
