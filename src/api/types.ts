// TypeScript mirror of docs/API.md. Offsets are UTF-16 code units.

export type FileKind = "pdf" | "image" | "word" | "excel" | "presentation" | "official" | "email" | "archive" | "text" | "log";
export const FILE_KINDS: FileKind[] = ["pdf", "image", "word", "excel", "presentation", "official", "email", "archive", "text", "log"];
/** Kinds a new folder starts with: everything but `.log` (can be huge). */
export const DEFAULT_KINDS: FileKind[] = ["pdf", "image", "word", "excel", "presentation", "official", "email", "archive", "text"];

export type ErrorCode =
  | "folder_missing"
  | "folder_duplicate"
  | "folder_nested"
  | "kinds_empty"
  | "schedule_invalid"
  | "file_missing"
  | "not_indexed"
  | "index_busy"
  | "index_io"
  | "ocr_unavailable"
  | "pdf_unavailable"
  | "query_empty"
  | "preview_unavailable"
  | "update_failed"
  | "ocr_language_unavailable"
  | "pack_invalid"
  | "pack_unsupported"
  | "pack_write"
  | "export_failed"
  | "member_unavailable"
  | "internal";

/** A shareable index pack (`.zarsiv`): one folder's read text, made on any computer. */
export interface PackInfo {
  path: string;
  /** Unix seconds. */
  createdAt: number;
  /** Unix seconds of the folder's last complete scan there, when known. */
  lastScanAt?: number | null;
  /** Modification times (Unix seconds) of the oldest and newest file in the pack. */
  oldestModified?: number | null;
  newestModified?: number | null;
  /** Files that could not be read on the computer that made the pack. */
  failureCount?: number;
  computer: string | null;
  /** The folder's path on the computer that made it. */
  sourceFolder: string;
  fileCount: number;
  sizeBytes: number;
  appVersion: string;
}

/** Name a pack gets when saved into its own folder (found there automatically). */
export const PACK_FILE_NAME = "Zoria Arşiv dizini.zarsiv";

export interface ApiError {
  code: ErrorCode;
  message: string;
}

/** How a folder participates in intranet delta-index sharing. */
export type FolderSyncMode = "local" | "publisher" | "subscriber";

export interface DeltaEntry {
  revision: number;
  file: string;
  createdAt: number;
  upserted: number;
  deleted: number;
  sizeBytes: number;
}

/** `<folder>/.zoria-index/manifest.json` written by a Publisher PC. */
export interface SharedManifest {
  format: number;
  packFormat: number;
  revision: number;
  baseRevision: number;
  baseFile: string;
  deltas: DeltaEntry[];
  updatedAt: number;
  publisher: string | null;
  sourceFolder: string;
  fileCount: number;
  ocrLanguage: string;
  vectorId: string;
  extractVersion: number;
  appVersion: string;
}

export interface SyncReport {
  mode: FolderSyncMode;
  revision: number;
  upserted: number;
  deleted: number;
  compacted: boolean;
  upToDate: boolean;
}

export interface FolderInfo {
  id: number;
  path: string;
  fileCount: number;
  indexedCount: number;
  failedCount: number;
  lowConfidenceCount: number;
  partialCount: number; // indexed files with ≥1 unreadable page
  lastScan: number | null;
  missing: boolean; // the folder itself is gone; its records are kept
  kinds: FileKind[]; // kinds indexed in this folder; never empty
  pendingEmbedCount?: number; // text read, semantic index pending (0 without a model)
  schedule?: FolderSchedule | null; // timed updates; null/absent = watched live
  syncMode?: FolderSyncMode;
  syncRevision?: number;
  syncLastAt?: number | null;
  syncCheckAcl?: boolean;
}

/** Timed folder updates, in the computer's local time. */
export interface FolderSchedule {
  days: number[]; // 0 = Monday … 6 = Sunday; a window past midnight belongs to its start day
  start: number; // minutes after midnight, 0–1439
  end: number; // at or before start = ends the next day
}

export type IndexPhase = "idle" | "scanning" | "indexing" | "embedding" | "committing";

export interface IndexProgress {
  phase: IndexPhase;
  total: number;
  done: number;
  failed: number;
  current: string | null;
  chunksDone?: number | null; // current embedding file; done/total remain file counts
  chunksTotal?: number | null;
  embeddingElapsedSecs?: number | null; // heartbeat during a blocking model run
  startedAt: number | null;
  finishedAt: number | null;
  watching: boolean;
  cancelling: boolean; // cancel requested, running OCR is being stopped
  cancelled: boolean; // last run was cancelled; a rescan resumes it
  found?: number; // while listing folders: supported files found so far
  queued?: number; // …of which new or changed, to be read
  textDone?: number; // first stage: files whose text is read (before their embed); `done` waits for it
  embedDone?: number; // second stage: files whose semantic index is done…
  embedTotal?: number; // …of the files that need one (0 without a model)
  unread?: number; // files a cancelled scan never read
  pendingEmbed?: number | null; // when idle: files waiting for their semantic index
}

export interface SearchRequest {
  query: string;
  kinds: FileKind[];
  modifiedAfter: number | null;
  modifiedBefore: number | null;
  minSize?: number | null; // bytes, inclusive
  maxSize?: number | null;
  /** Optional registered folder ID to scope search to a single folder. */
  folderId?: number | null;
  /** Result order; relevance when absent. */
  sort?: SearchSort;
  limit: number;
  offset: number;
}

/** Result order: ranked, or the whole result set by date, name, size or folder. */
export type SearchSort = "relevance" | "newest" | "oldest" | "nameAsc" | "nameDesc" | "largest" | "smallest" | "folder";
export const SEARCH_SORTS: readonly SearchSort[] = ["relevance", "newest", "oldest", "nameAsc", "nameDesc", "largest", "smallest", "folder"];

export type ExportFormat = "xlsx" | "csv";

/** The words of an exported file, in the UI language. */
export interface ExportLabels {
  sheet: string;
  headers: string[];
  kinds: Record<string, string>;
}

export interface ExportResult {
  path: string;
  rows: number;
}

export type Range = [number, number];

export interface Snippet {
  page: number | null;
  text: string;
  highlights: Range[];
}

export interface SearchHit {
  path: string;
  fileName: string;
  folder: string;
  kind: FileKind;
  size: number;
  modified: number;
  pageCount: number;
  lowConfidencePages: number;
  ocrPages: number;
  failedPages: number; // pages that could not be read (not searchable)
  semanticOnly: boolean; // in the results only via vector similarity ("anlamca benzer")
  nameOnly?: boolean; // found only by its file name (no page text matched)
  hitCount?: number; // total matched occurrences across pages
  matchedPages?: number; // number of pages with >=1 match
  score: number;
  snippets: Snippet[];
}

export interface DuplicateGroup {
  contentHash: string;
  size: number;
  wastedBytes: number;
  paths: string[];
}

export interface RerankStatus {
  configured: boolean;
  enabled: boolean;
  ready: boolean;
  modelDir: string | null;
  detail: string;
}

export interface LlmConfig {
  serverPath: string | null;
  modelPath: string | null;
}

export interface LlmStatus {
  configured: boolean;
  ready: boolean;
  running: boolean;
  serverPath: string | null;
  modelPath: string | null;
  modelName: string | null;
  detail: string;
}

export interface LlmCitation {
  path: string;
  fileName: string;
  page: number;
}

export interface LlmAnswer {
  text: string;
  citations: LlmCitation[];
  model: string;
  tookMs: number;
  notFound: boolean;
}

export interface QueryTranslation {
  query: string;
  raw: string;
  model: string;
  tookMs: number;
}

export interface SearchResponse {
  total: number;
  hits: SearchHit[];
  tookMs: number;
}

export type TextSource = "text_layer" | "ocr" | "native";

export interface PageView {
  index: number;
  text: string;
  source: TextSource;
  confidence: number | null;
  lowConfidence: boolean;
  highlights: Range[];
  error: string | null; // set when this page could not be read
}

export interface DocumentView {
  path: string;
  fileName: string;
  kind: FileKind;
  size: number;
  modified: number;
  pages: PageView[];
}

export interface PageImage {
  page: number;
  width: number;
  height: number;
  dataUrl: string; // data:image/jpeg;base64,…
}

/** A word on a scanned page, in fractions (0..1) of the page image. */
export interface WordBox {
  text: string;
  x: number;
  y: number;
  w: number;
  h: number;
}

/** The words that match the query on one scanned page (empty for pages
 *  that have a text layer, whose picture carries no OCR words). */
export interface PageMatches {
  page: number;
  boxes: WordBox[];
}

export interface UpdateInfo {
  enabled: boolean; // false: this build has no updater key, checks are off
  available: boolean;
  version: string | null;
  notes: string | null;
}

export type FailureReason =
  | "encrypted"
  | "access_denied"
  | "network"
  | "in_use"
  | "too_large"
  | "timeout"
  | "engine_missing"
  | "damaged"
  | "unsupported"
  | "ocr_failed"
  | "other";

export interface FailureInfo {
  path: string;
  error: string;
  reason?: FailureReason; // why, for the Turkish explanation (raw `error` is the detail)
  at: number;
  failedPages: number | null; // partial file: unreadable pages; null = whole file failed
  pageCount: number | null;
}

export interface AppInfo {
  version: string;
  ocrReady: boolean;
  ocrDetail: string;
  pdfReady: boolean;
  pdfDetail: string;
  semanticReady: boolean; // EmbeddingGemma 2 loaded → hybrid search is on
  semanticDetail: string;
  indexDir: string;
  documentCount: number;
}

/** One open-source component shipped inside the app. */
export interface NoticeItem {
  name: string;
  version: string;
  license: string; // SPDX expression or the package's own wording
  url: string;
  note?: string; // English
  note_tr?: string;
  texts: string[]; // keys into NoticeData.texts
}

export interface NoticeGroup {
  id: string;
  title: string; // English
  title_tr?: string;
  items: NoticeItem[];
}

/** resources/licenses/third-party.json (scripts/gen-notices.py). */
export interface NoticeData {
  generated: string;
  acknowledgements: string[]; // English
  acknowledgements_tr?: string[];
  groups: NoticeGroup[];
  texts: Record<string, { title: string; text: string }>;
}

export interface LegalTexts {
  notices: NoticeData;
  noticesFile: string; // THIRD_PARTY_NOTICES.txt in the install dir
  terms: string; // KULLANIM_KOSULLARI.txt
  termsEn: string; // TERMS.txt
  license: string; // the app's own LICENSE (Apache-2.0)
}

/** Document language for scanned pages (Settings). */
export interface OcrLanguageInfo {
  language: string; // tur | eng | tur+eng
  available: string[];
  pendingRereads: number;
}
