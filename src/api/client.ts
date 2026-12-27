// Typed access to the Rust backend. Outside Tauri (plain `vite` in a browser)
// an in-memory mock is used so the UI can be developed and screenshotted.

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open, save } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";

import { createMockBackend } from "./mock";
import type {
  ApiError,
  AppInfo,
  DocumentView,
  DuplicateGroup,
  ExportFormat,
  ExportLabels,
  ExportResult,
  ErrorCode,
  FailureInfo,
  FileKind,
  FolderInfo,
  FolderSchedule,
  FolderSyncMode,
  IndexProgress,
  LegalTexts,
  LlmAnswer,
  LlmConfig,
  LlmStatus,
  OcrLanguageInfo,
  PackInfo,
  PageImage,
  PageMatches,
  QueryTranslation,
  RerankStatus,
  SharedManifest,
  SyncReport,
  UpdateInfo,
  SearchRequest,
  SearchResponse,
} from "./types";
import { PACK_FILE_NAME } from "./types";

export interface Backend {
  appInfo(): Promise<AppInfo>;
  listFolders(): Promise<FolderInfo[]>;
  /** With `pack`: start from that index pack, read only what changed. */
  addFolder(path: string, kinds: FileKind[], pack?: string | null): Promise<FolderInfo>;
  /** Save dialog (defaults to the folder itself), then writes the pack; null when cancelled. */
  exportFolderPack(id: number, folderPath: string): Promise<PackInfo | null>;
  /** The pack saved inside a folder under its standard name, if any. */
  findFolderPack(folderPath: string): Promise<PackInfo | null>;
  /** Intranet shared delta-index manifest inside `<folder>/.zoria-index/`, if any. */
  findSharedManifest(folderPath: string): Promise<SharedManifest | null>;
  /** Adds a shared folder in read-only Subscriber mode (never scans or OCRs). */
  addFolderSubscriber(path: string, kinds: FileKind[], checkAcl: boolean): Promise<FolderInfo>;
  /** Switches a folder's sharing role (`local` | `publisher` | `subscriber`). */
  setFolderSync(id: number, mode: FolderSyncMode, checkAcl: boolean): Promise<FolderInfo>;
  /** Publishes base/delta pack for a Publisher folder right now. */
  publishFolderSync(id: number): Promise<SyncReport>;
  /** Pulls new deltas for a Subscriber folder right now. */
  syncFolder(id: number): Promise<SyncReport>;
  /** Intranet offline update folder path (`\\server\share`), or null. */
  intranetUpdateDir(): Promise<string | null>;
  setIntranetUpdateDir(dir: string | null): Promise<string | null>;
  /** Identical files (same SHA-256) across indexed folders. */
  listDuplicates(): Promise<DuplicateGroup[]>;
  /** Custom institution synonym lines (`a = b, c`). */
  customSynonyms(): Promise<string>;
  setCustomSynonyms(text: string): Promise<string>;
  /** Whether embedded images inside DOCX/PPTX files are OCR'd. */
  officeImageOcr(): Promise<boolean>;
  setOfficeImageOcr(enabled: boolean): Promise<boolean>;
  /** Optional offline ONNX cross-encoder reranker (M4A). */
  rerankStatus(): Promise<RerankStatus>;
  setReranker(modelDir: string | null, enabled: boolean): Promise<RerankStatus>;
  /** Optional offline 1.5B–2B local LLM sidecar (M4B). */
  llmStatus(): Promise<LlmStatus>;
  setLlmConfig(config: LlmConfig): Promise<LlmStatus>;
  summarizeDocument(path: string, lang: string): Promise<LlmAnswer>;
  askDocuments(paths: string[], question: string, lang: string): Promise<LlmAnswer>;
  translateNaturalQuery(prompt: string): Promise<QueryTranslation>;
  /** Picks a single file with optional extension filter (llama-server.exe, .gguf). */
  pickFile(label: string, extensions?: string[]): Promise<string | null>;
  /** Picks a single folder (used in Settings for intranet update/model folders). */
  pickSingleFolder(): Promise<string | null>;
  /** Open dialog for a `.zarsiv` file, then what it holds; null when cancelled. */
  pickPack(): Promise<PackInfo | null>;
  setFolderKinds(id: number, kinds: FileKind[]): Promise<FolderInfo>;
  setFolderSchedule(id: number, schedule: FolderSchedule | null): Promise<FolderInfo>;
  cancelIndexing(): Promise<boolean>;
  removeFolder(id: number): Promise<void>;
  reindex(folderId: number | null): Promise<void>;
  completeEmbeddings(): Promise<void>;
  indexStatus(): Promise<IndexProgress>;
  listFailures(folderId: number | null): Promise<FailureInfo[]>;
  retryFailures(folderId: number | null): Promise<number>;
  search(request: SearchRequest): Promise<SearchResponse>;
  /** Save dialog, then every result of `request` (in its order) to an Excel or CSV file; null when cancelled. */
  exportResults(request: SearchRequest, format: ExportFormat, labels: ExportLabels, defaultName: string): Promise<ExportResult | null>;
  getDocument(path: string, query: string): Promise<DocumentView>;
  getPageImage(path: string, page: number, width: number): Promise<PageImage>;
  /** Where the query's words sit on a scanned page; the first call per page reads it again (seconds). */
  getPageMatches(path: string, page: number, query: string): Promise<PageMatches>;
  /** The file inside an archive that `page` of its preview comes from, opened from a read-only copy. */
  openArchiveMember(path: string, page: number): Promise<void>;
  checkUpdate(): Promise<UpdateInfo>;
  installUpdate(): Promise<void>;
  openPath(path: string): Promise<void>;
  revealPath(path: string): Promise<void>;
  /** A web page (the source code) in the default browser. */
  openUrl(url: string): Promise<void>;
  /** About page: bundled license notices and the terms of use. */
  legalTexts(): Promise<LegalTexts>;
  /** Settings: document language for scanned pages. */
  ocrLanguage(): Promise<OcrLanguageInfo>;
  setOcrLanguage(language: string): Promise<OcrLanguageInfo>;
  /** Folders the user picked (several at once allowed); empty when cancelled. */
  pickFolders(): Promise<string[]>;
  onProgress(handler: (progress: IndexProgress) => void): Promise<() => void>;
  onChanged(handler: (documentCount: number) => void): Promise<() => void>;
}

const CODES: readonly ErrorCode[] = [
  "folder_missing",
  "folder_duplicate",
  "folder_nested",
  "kinds_empty",
  "file_missing",
  "not_indexed",
  "index_busy",
  "index_io",
  "ocr_unavailable",
  "pdf_unavailable",
  "query_empty",
  "preview_unavailable",
  "update_failed",
  "ocr_language_unavailable",
  "schedule_invalid",
  "pack_invalid",
  "pack_unsupported",
  "pack_write",
  "export_failed",
  "member_unavailable",
  "internal",
];

function isErrorCode(value: unknown): value is ErrorCode {
  return typeof value === "string" && CODES.some((code) => code === value);
}

/** Normalize anything thrown across the IPC boundary into an ApiError. */
export function toApiError(error: unknown): ApiError {
  if (error && typeof error === "object" && "code" in error) {
    const message = "message" in error ? String(error.message) : "";
    return { code: isErrorCode(error.code) ? error.code : "internal", message };
  }
  return { code: "internal", message: String(error) };
}

function tauriBackend(): Backend {
  const call = async <T>(command: string, args?: Record<string, unknown>): Promise<T> => {
    try {
      return await invoke<T>(command, args);
    } catch (error) {
      throw toApiError(error);
    }
  };
  return {
    appInfo: () => call("app_info"),
    listFolders: () => call("list_folders"),
    addFolder: (path, kinds, pack) => call("add_folder", { path, kinds, pack: pack ?? null }),
    exportFolderPack: async (id, folderPath) => {
      const separator = folderPath.includes("\\") ? "\\" : "/";
      const base = folderPath.endsWith(separator) ? folderPath : folderPath + separator;
      const target = await save({
        defaultPath: base + PACK_FILE_NAME,
        filters: [{ name: "Zoria Arşiv", extensions: ["zarsiv"] }],
      });
      if (target === null) return null;
      return call<PackInfo>("export_folder_pack", { id, path: target });
    },
    findFolderPack: (folderPath) => call("find_folder_pack", { path: folderPath }),
    findSharedManifest: (folderPath) => call("find_shared_manifest", { path: folderPath }),
    addFolderSubscriber: (path, kinds, checkAcl) => call("add_folder_subscriber", { path, kinds, checkAcl }),
    setFolderSync: (id, mode, checkAcl) => call("set_folder_sync", { id, mode, checkAcl }),
    publishFolderSync: (id) => call("publish_folder_sync", { id }),
    syncFolder: (id) => call("sync_folder", { id }),
    intranetUpdateDir: () => call("intranet_update_dir"),
    setIntranetUpdateDir: (dir) => call("set_intranet_update_dir", { dir }),
    listDuplicates: () => call("list_duplicates"),
    customSynonyms: () => call("custom_synonyms"),
    setCustomSynonyms: (text) => call("set_custom_synonyms", { text }),
    officeImageOcr: () => call("office_image_ocr"),
    setOfficeImageOcr: (enabled) => call("set_office_image_ocr", { enabled }),
    rerankStatus: () => call("rerank_status"),
    setReranker: (modelDir, enabled) => call("set_reranker", { modelDir, enabled }),
    llmStatus: () => call("llm_status"),
    setLlmConfig: (config) => call("set_llm_config", { config }),
    summarizeDocument: (path, lang) => call("summarize_document", { path, lang }),
    askDocuments: (paths, question, lang) => call("ask_documents", { paths, question, lang }),
    translateNaturalQuery: (prompt) => call("translate_natural_query", { prompt }),
    pickFile: async (label, extensions) => {
      const picked = await open({
        directory: false,
        multiple: false,
        filters: extensions && extensions.length > 0 ? [{ name: label, extensions }] : undefined,
      });
      if (picked === null || Array.isArray(picked)) return null;
      return picked;
    },
    pickSingleFolder: async () => {
      const picked = await open({ directory: true, multiple: false });
      if (picked === null || Array.isArray(picked)) return null;
      return picked;
    },
    pickPack: async () => {
      const picked = await open({ multiple: false, filters: [{ name: "Zoria Arşiv", extensions: ["zarsiv"] }] });
      if (picked === null || Array.isArray(picked)) return null;
      return call<PackInfo>("pack_info", { path: picked });
    },
    setFolderKinds: (id, kinds) => call("set_folder_kinds", { id, kinds }),
    setFolderSchedule: (id, schedule) => call("set_folder_schedule", { id, schedule }),
    cancelIndexing: () => call("cancel_indexing"),
    removeFolder: (id) => call("remove_folder", { id }),
    reindex: (folderId) => call("reindex", { folderId }),
    completeEmbeddings: () => call("complete_embeddings"),
    indexStatus: () => call("index_status"),
    listFailures: (folderId) => call("list_failures", { folderId }),
    retryFailures: (folderId) => call("retry_failures", { folderId }),
    search: (request) => call("search", { request }),
    exportResults: async (request, format, labels, defaultName) => {
      const target = await save({
        defaultPath: `${defaultName}.${format}`,
        filters: [format === "xlsx" ? { name: "Excel", extensions: ["xlsx"] } : { name: "CSV", extensions: ["csv"] }],
      });
      if (target === null) return null;
      const rows = await call<number>("export_results", { request, format, path: target, labels });
      return { path: target, rows };
    },
    getDocument: (path, query) => call("get_document", { path, query }),
    getPageImage: (path, page, width) => call("get_page_image", { path, page, width }),
    getPageMatches: (path, page, query) => call("get_page_matches", { path, page, query }),
    openArchiveMember: (path, page) => call("open_archive_member", { path, page }),
    checkUpdate: () => call("check_update"),
    installUpdate: () => call("install_update"),
    openPath: (path) => call("open_path", { path }),
    revealPath: (path) => call("reveal_path", { path }),
    openUrl: async (url) => {
      try {
        await openUrl(url);
      } catch (error) {
        throw toApiError(error);
      }
    },
    legalTexts: async () => {
      const raw = await call<{ json: string; file: string; terms: string; termsEn: string; license: string }>(
        "third_party_notices",
      );
      return {
        notices: JSON.parse(raw.json),
        noticesFile: raw.file,
        terms: raw.terms,
        termsEn: raw.termsEn,
        license: raw.license,
      };
    },
    ocrLanguage: () => call("ocr_language"),
    setOcrLanguage: (language) => call("set_ocr_language", { language }),
    pickFolders: async () => {
      const picked = await open({ directory: true, multiple: true });
      if (picked === null) return [];
      return Array.isArray(picked) ? picked : [picked];
    },
    onProgress: (handler) => listen<IndexProgress>("index://progress", (e) => handler(e.payload)),
    onChanged: (handler) =>
      listen<{ documentCount: number }>("index://changed", (e) => handler(e.payload.documentCount)),
  };
}

let backend: Backend | null = null;

export function getBackend(): Backend {
  backend ??= "__TAURI_INTERNALS__" in window ? tauriBackend() : createMockBackend();
  return backend;
}
