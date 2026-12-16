# Zoria Arşiv command contract (UI ↔ Rust)

Single source of truth for the Tauri boundary. TypeScript mirror: `src/api/types.ts`.
All offsets sent to the UI are **UTF-16 code-unit offsets** (JavaScript string indices).
Timestamps are Unix seconds (UTC). Errors reject the `invoke` promise with `ApiError`.

## Types

```ts
type FileKind = "pdf" | "image" | "word" | "excel" | "presentation" | "official" | "email" | "archive" | "text" | "log";
// pdf .pdf · image .jpg .jpeg .png .tif .tiff .bmp · word .docx .doc .odt .rtf · excel .xlsx .xlsm .xls .ods
// presentation .pptx .ppt .odp (page = slide) · official .udf (UYAP) .eyp (e-Yazışma: page 1 metadata,
// then cover letter and attachments; encrypted content = failed page) · email .eml .msg (page 1 headers
// and body, then attachments) .pst (Outlook data file: page 1 lists the folders, then one page per item
// headed "Folder: …", then its attachments; .ost is not read) · archive .zip .7z .rar (page 1 lists every
// member, then each readable member with its own reader, its first page headed by its file name;
// archives inside archives are listed, not opened)
// text .txt .csv .md .json .xml .html .htm
// log .log (not in a new folder's default selection)

interface ApiError { code: ErrorCode; message: string }   // message: English diagnostic
type ErrorCode =
  | "folder_missing" | "folder_duplicate" | "folder_nested" | "kinds_empty"
  | "file_missing" | "not_indexed"
  | "index_busy" | "index_io" | "ocr_unavailable" | "pdf_unavailable"
  | "query_empty" | "preview_unavailable" | "update_failed"
  | "ocr_language_unavailable"
  | "pack_invalid" | "pack_unsupported" | "pack_write" | "export_failed" | "member_unavailable" | "internal";

// Index pack (`.zarsiv`): one folder's catalog records with folder-relative
// paths, made on any computer (crates/arsiv-core/src/pack.rs).
interface PackInfo {
  path: string; createdAt: number;   // unix seconds
  computer: string | null;           // COMPUTERNAME of the maker
  sourceFolder: string;              // the folder's path on that computer
  fileCount: number; sizeBytes: number; appVersion: string;
}

interface FolderInfo {
  id: number; path: string;
  fileCount: number;      // supported files found at last scan
  indexedCount: number;   // successfully indexed
  failedCount: number;    // extraction failures + directory traversal issues (see listFailures)
  lowConfidenceCount: number; // files with ≥1 low-confidence OCR page
  partialCount: number;   // indexed files with ≥1 unreadable page (see listFailures)
  lastScan: number | null;
  missing: boolean;       // folder itself not found (deleted/renamed/unplugged); records kept
  kinds: FileKind[];      // kinds indexed in this folder (never empty; default: all)
  pendingEmbedCount: number; // text read, semantic index pending (embedded=0); 0 without a model
}

type IndexPhase = "idle" | "scanning" | "indexing" | "embedding" | "committing";
interface IndexProgress {
  phase: IndexPhase;
  total: number;          // files queued in this run
  done: number;           // processed (ok + failed)
  failed: number;
  current: string | null; // path being processed (while chunks are reported: the file being embedded)
  chunksDone?: number;    // chunks of the file being embedded, in the `embedding` backfill and while a
  chunksTotal?: number;   // scan embeds a file (one file at a time); absent otherwise
  embeddingElapsedSecs?: number; // seconds that file has been embedding
  startedAt: number | null;
  finishedAt: number | null;
  watching: boolean;      // live folder watcher active
  cancelling: boolean;    // cancel requested; running OCR is being stopped
  cancelled: boolean;     // the last run was cancelled before it finished (reset when a run starts)
  textDone: number;       // first stage: files whose text is read (counted before their embed; `done` waits for it)
  embedDone: number;      // second stage: files whose semantic index finished in this run…
  embedTotal: number;     // …of the files needing one (readable text + working model; grows while
                          // text is read; in the `embedding` backfill = the pending list). 0 without a model
  unread: number;         // files a cancelled scan never read (0 otherwise)
  pendingEmbed?: number;  // only while idle: catalogued files waiting for their semantic index;
                          // absent without a model
}

interface SearchRequest {
  query: string;
  kinds: FileKind[];          // empty = all
  modifiedAfter: number | null;
  modifiedBefore: number | null;
  minSize?: number | null;    // bytes, inclusive
  maxSize?: number | null;
  sort?: SearchSort;          // absent = "relevance"
  limit: number;              // 1..200
  offset: number;
}
// "relevance" ranks; every other order sorts the whole result set (not only the page shown):
// newest/oldest by file date, nameAsc/nameDesc by file name (Turkish alphabet, numbers by value),
// largest/smallest by size, folder by folder then name.
type SearchSort = "relevance" | "newest" | "oldest" | "nameAsc" | "nameDesc" | "largest" | "smallest" | "folder";

type ExportFormat = "xlsx" | "csv";
interface ExportLabels {           // the exported file's words, in the UI language
  sheet: string; headers: string[]; kinds: Record<string, string>;
}

interface Snippet {
  page: number | null;        // 0-based page, null if unknown
  text: string;
  highlights: [number, number][]; // [start, end) UTF-16 offsets into text
}

interface SearchHit {
  path: string; fileName: string; folder: string; kind: FileKind;
  size: number; modified: number;
  pageCount: number;
  lowConfidencePages: number;  // count of OCR pages under the confidence floor
  ocrPages: number;            // pages whose text came from OCR
  failedPages: number;         // pages that could not be read (render/OCR error); not searchable
  semanticOnly: boolean;       // in results only via vector similarity ("Anlamca benzer")
  nameOnly: boolean;           // found only by its file name; listed before content matches, newest first
  score: number;
  snippets: Snippet[];         // up to 3, best first
}

interface SearchResponse {
  total: number;      // exact number of files matching query + filters (not capped by limit/offset)
  hits: SearchHit[];  // the requested window, best first
  tookMs: number;
}

type TextSource = "text_layer" | "ocr" | "native";
interface PageView {
  index: number; text: string; source: TextSource;
  confidence: number | null;   // OCR mean word confidence 0..1
  lowConfidence: boolean;
  highlights: [number, number][]; // query term matches, UTF-16 offsets
  error: string | null;        // set when the page could not be read (text is empty)
}
interface DocumentView {
  path: string; fileName: string; kind: FileKind; size: number; modified: number;
  pages: PageView[];
}

interface PageImage {
  page: number; width: number; height: number;
  dataUrl: string;             // "data:image/jpeg;base64,…" (CSP img-src data:)
}

// A word on a scanned page, in fractions (0..1) of the page image (Tesseract TSV word boxes).
interface WordBox { text: string; x: number; y: number; w: number; h: number }
interface PageMatches {
  page: number;
  boxes: WordBox[];            // reading order; empty for pages with a text layer or no OCR words
}

interface UpdateInfo {
  enabled: boolean;            // false: build has no updater public key → never checks
  available: boolean;
  version: string | null;
  notes: string | null;
}

interface FailureInfo {
  reason: "encrypted" | "access_denied" | "too_large" | "timeout" | "engine_missing" | "damaged" | "unsupported" | "ocr_failed" | "other";
  path: string; error: string; at: number;
  failedPages: number | null;  // partial file: unreadable page count; null = whole-file failure or directory traversal issue
  pageCount: number | null;
}

interface AppInfo {
  version: string;
  ocrReady: boolean;   ocrDetail: string;   // Tesseract read a built-in test image with the tur model
                                            // (same --tessdata-dir as real pages); probed once, cached
  pdfReady: boolean;   pdfDetail: string;   // bundled pdfium loadable
  semanticReady: boolean; semanticDetail: string; // EmbeddingGemma 2 loaded → hybrid search on
  indexDir: string;
  documentCount: number;
}
```

// Document language for scanned pages (Settings).
interface OcrLanguageInfo {
  language: string;        // Tesseract code: "tur" | "eng" | "tur+eng"
  available: string[];     // choices whose models are installed, in that order
  pendingRereads: number;  // indexed scans read with another language, still to be read again
}

// About page texts.
interface Notices {
  json: string;            // resources/licenses/third-party.json (groups/notes in English, `*_tr` copies)
  file: string;            // absolute path of licenses\THIRD_PARTY_NOTICES.txt
  terms: string;           // Turkish terms of use
  termsEn: string;         // English terms of use
  license: string;         // the app's own LICENSE (Apache-2.0)
}

## Commands (`invoke(name, args)`)

| Command | Args | Returns |
|---|---|---|
| `app_info` | – | `AppInfo` |
| `list_folders` | – | `FolderInfo[]` |
| `add_folder` | `{ path: string, kinds?: FileKind[], pack?: string \| null }` | `FolderInfo` (starts indexing that folder; `kinds` omitted = all; `[]` → `kinds_empty`). With `pack`: the pack is copied locally, its records are re-rooted at `path` (kinds filtered, vectors kept only for the same `VECTOR_ID`, failures only for the same extractor generation), then the folder scan rebuilds the search index and reads only files whose size/mtime differ. A running scan is cancelled for the import and resumed. Bad pack → `pack_invalid`, newer format → `pack_unsupported`; no folder is added then |
| `export_folder_pack` | `{ id: number, path: string }` | `PackInfo` — writes the folder's pack to `path` (built in local scratch, copied beside `path` under a temporary name, then renamed); consistent snapshot while indexing goes on; write failure → `pack_write` |
| `pack_info` | `{ path: string }` | `PackInfo` (`pack_invalid` / `pack_unsupported`) |
| `find_folder_pack` | `{ path: string }` | `PackInfo \| null` — the pack saved inside that folder as `Zoria Arşiv dizini.zarsiv` |
| `set_folder_kinds` | `{ id: number, kinds: FileKind[] }` | `FolderInfo` — stored per folder; records of unselected kinds are dropped, newly selected kinds are scanned; `[]` → `kinds_empty`, unknown id → `folder_missing` |
| `set_folder_schedule` | `{ id: number, schedule: FolderSchedule \| null }` | `FolderInfo` — timed updates (see `FolderSchedule` in `src/api/types.ts`); `null` = watched live; invalid → `schedule_invalid` |
| `cancel_indexing` | – | `boolean` — false when nothing was running; returns at once, outcome via `index://progress` |
| `remove_folder` | `{ id: number }` | `void` (removes its documents from the index) |
| `reindex` | `{ folderId: number \| null }` | `void` (rescan one or all; incremental by size+mtime) |
| `complete_embeddings` | – | `void` — starts the embedding backfill now (files with `embedded=0`); returns at once, progress via `index://progress` (`phase: "embedding"`) |
| `ocr_language` | – | `OcrLanguageInfo` |
| `set_ocr_language` | `{ language: string }` | `OcrLanguageInfo` — saved in the catalog; scans read with another language are read again in the background (their old text stays searchable until then); unknown or not installed → `ocr_language_unavailable` |
| `index_status` | – | `IndexProgress` |
| `list_failures` | `{ folderId: number \| null }` | `FailureInfo[]` |
| `retry_failures` | `{ folderId: number \| null }` | `number` (files queued for an immediate re-read) |
| `search` | `{ request: SearchRequest }` | `SearchResponse` |
| `export_results` | `{ request: SearchRequest, format: ExportFormat, path: string, labels: ExportLabels }` | `number` — rows written. Every result of the search (limit/offset ignored), in its sort order: no., file name, folder, kind, size (bytes), modified, pages, matched page, excerpt, full path (titles from `labels.headers`). `.xlsx` is a one-sheet workbook with a frozen, filtered header row; `.csv` is UTF-8 with BOM and `;` separators. Written beside `path` under a temporary name, then renamed; failure → `export_failed` |
| `get_document` | `{ path: string, query: string }` | `DocumentView` |
| `get_page_image` | `{ path: string, page: number, width: number }` | `PageImage` — PDF page (pdfium) or the image itself, scaled to `width` (clamped 200–2400) px; Word/Excel → `preview_unavailable`; LRU-cached |
| `get_page_matches` | `{ path: string, page: number, query: string }` | `PageMatches` — the words of an OCR'd page that the query's terms match (same folding, wildcards and typo tolerance as the text highlights), from Tesseract's word boxes; the page is read again only when its boxes are not cached (16 pages) |
| `open_archive_member` | `{ path: string, page: number }` | `void` — the file inside an indexed archive that `page` comes from (matched through the listing on page 1, in member order) is copied read-only into a new folder under `%TEMP%\Zoria Arşiv\arşivden açılan` and opened in its default program; copies older than a day are removed on the next call. Not an archive, the listing page, a member no longer in the archive, or an encrypted member → `member_unavailable` |
| `check_update` | – | `UpdateInfo` (GitHub Releases `latest.json`; `enabled:false` without a configured key) |
| `install_update` | – | `void` — downloads, verifies the signature, installs, restarts |
| `open_path` | `{ path: string }` | `void` (default app) |
| `reveal_path` | `{ path: string }` | `void` (Explorer, file selected) |
| `third_party_notices` | – | `Notices` |

## Query syntax

Plain words rank as before. Fields narrow the result set (`crates/arsiv-core/src/query.rs`):
`ad:` file name · `klasör:` folder path · `tür:pdf,word` kind · `yazar:` document author ·
`konu:` title, e-mail subject or an official letter's "Konu:" line · `kimden:` / `kime:`
e-mail and EYP sender / recipients · `tarih:` a date written in the text (`12.03.2024`,
`12 Mart 2024`, `03.2024`, `2024`, `2023..2024`, open ends `..2020`) · `değişti:` the file
date, same forms. Quoted values keep spaces (`konu:"kira artışı"`), `-klasör:yedek` rules a
field out, English names work too (`name:`, `type:`, `date:`, `from:`). Field values fold
Turkish letters and case like the text does. An unknown name (`saat:10`) stays a plain word.

## Events (`listen(name)`)

| Event | Payload | When |
|---|---|---|
| `index://progress` | `IndexProgress` | at most ~5×/s while running, and on phase change |
| `index://changed` | `{ documentCount: number }` | after each index commit and after embedding backfill adds vectors (re-run search and invalidate the selected preview) |

## Behaviour guarantees

- Search is offline BM25 over Turkish-normalized tokens (İ/ı aware) plus an
  ASCII-folded field, so `sozlesme` matches `sözleşme`. Terms are OR-combined;
  documents matching more terms rank higher. Turkish inflections (single-suffix
  stems, Snowball stems, prefix continuations), English plural/verb forms,
  one-edit typos, proximity and office synonyms add lower-ranked matches.
- Text in double quotes (`"kira sözleşmesi"`, also “…”) must occur as an exact
  phrase (diacritic-insensitive); unquoted words stay OR-combined.
- Canonically equivalent NFC/NFD words match with offsets in the original
  text. One-edit matches are also used by snippets and preview highlights.
  Filename matching folds apostrophes symmetrically; multipart numeric
  amounts/dates require adjacent numeric tokens, while single-number filename
  prefixes remain supported.
- Operators (`crates/arsiv-core/src/query.rs`): `-w`/`DEĞİL`/`NOT` exclude files containing w, `+w`/`VE`/`AND`
  require w, `a YAKIN/n b` (`w/n`, `NEAR/n`) needs both within n words on one page, `*`/`?` wildcards.
  `w~`/`w~2` add fuzzy (edit distance 1/2) matches to the ranking; `w&` adds w's synonyms at full weight.
  `SearchRequest.minSize/maxSize` (bytes, inclusive) keep files within the bounds.
  Constraints apply to every result (BM25, vector-only, file-name); operators are capitals only.
- BM25, configured semantic candidates and filename promotions form a stable
  union before pagination. `total` and ordering do not depend on `limit` or
  `offset`; the semantic candidate budget is fixed by `HybridOptions`, not
  by the requested page. Large-page snippets read bounded overlapping windows
  when the match is beyond the initial text prefix.
- `lowConfidence` marks OCR pages whose mean Tesseract word confidence is below
  the floor `LOW_CONFIDENCE_FLOOR` (0.60); the text is still indexed.
- A file that fails extraction is never silently dropped: it appears in
  `list_failures` and in `FolderInfo.failedCount`.
- A page that fails to render or OCR does not fail its file: the page is kept
  with empty text and `PageView.error`, the other pages are indexed, and the
  file is listed by `list_failures` with `failedPages`/`pageCount` (and counted
  in `FolderInfo.partialCount`). Only a file whose every page failed is a
  whole-file failure.
- The search index carries a schema version. An index from another version
  is discarded at start-up and rebuilt from the catalog's stored page text
  (no re-extraction, no OCR); progress is reported as a normal indexing run.
- Catalog schema 12 records subsecond file freshness separately from public
  epoch-second dates and filters. Legacy fractions are adopted only after
  matching the stored content hash, preserving cached OCR and embeddings.
  Index schema 3 rebuilds from cached pages for the Unicode tokenization change.
- A catalog generation is dirtied transactionally with searchable file
  mutations and acknowledged only after Tantivy commit and reader reload.
  Interrupted nonempty indexes are reconciled at startup or before later
  mutations; clean starts do not rebuild. Pre-upgrade catalogs reconcile once.
- Folder watching covers directories: deleting or renaming a sub-folder drops
  (and, for a rename, re-adds under the new name) every record below it. A
  watched root that disappears is never cleaned up automatically: its records
  stay, `FolderInfo.missing` turns true and `index://changed` fires so the UI
  re-reads folders. `reindex` re-attaches the watcher once it is back.
- Full scans and watcher batches exclude child symlinks/junctions, including
  redirected ancestors; explicitly selected roots resolve to canonical paths.
  Folder aliases are rejected, case-only renames keep one file identity, and
  directory-to-file replacement removes the former descendants.
- Incomplete traversal preserves records under failed scopes and reports
  directory issues through `list_failures`; `retry_failures` retries those
  directory paths too. A traversal issue does not replace a cached document.
- Every command except `index_status` runs on a background thread; the UI
  thread never waits on SQLite, Tantivy or Tesseract.
- File kinds are chosen per folder and kept in the catalog. Scans and the
  folder watcher only consider the selected kinds. Unselecting a kind removes
  that folder's records of it (indexed and failed) from catalog and index —
  also while the folder is missing, and even if a run is cancelled; newly
  selected kinds are picked up by a rescan of the folder.
- `cancel_indexing` stops the running scan cleanly: no new file starts,
  running Tesseract processes are killed, a file that did not finish is
  written neither as indexed nor as failed (a PDF is never stored with only
  some pages), files finished so far stay indexed and committed, and queued
  scans/watcher batches are dropped. `IndexProgress` goes `cancelling: true`
  → `phase: "idle", cancelled: true`. Records of files that vanished are kept
  until a full rescan. `reindex` resumes: it is incremental (size + precise
  mtime), so only unfinished/changed files are read. Hashing is cancellable;
  files already over a known input budget are not hashed first. Text and semantic index are separate
  stages: a cancel can leave files whose text is read (keyword search works)
  but whose embedding is pending — the idle snapshot reports them in
  `pendingEmbed` and files never read in `unread`. The next scan finishes
  both; `complete_embeddings` finishes the embeddings without a rescan.

## File-reading budgets

Limits are per document and independent of the search result window. Exceeding
a limit produces a recorded file error rather than a partially accepted
document; malformed workbook parser errors stay local to that file.

| Input | Limit |
|---|---|
| Plain text / log | 16 MiB encoded input |
| Image | 64 MiB encoded input; 20,000 px per edge; 50 million pixels; 128 MiB decoded output |
| DOCX / XLSX / XLSM | 64 MiB encoded input; 4,096 ZIP entries |
| Office XML / expanded members | 8 MiB per selected DOCX member or per XLSX member; 32 MiB aggregate |
| Office extracted text | 16 MiB per document |
| Workbook structure | 100,000 shared strings; 256 sheets; 250,000 cells in a sheet's dense rectangle and actual entries; 1 million actual cells per workbook |

Image dimensions/output allocation are checked before orientation decoding,
OCR and preview resizing. Workbook counts, cell references and actual ranges
are inspected before dense cell materialization, including files whose
declared dimensions/counts are incomplete. DOCX expansion checks actual bytes
and cancellation while reading. XLSX text preserves interior empty columns.
