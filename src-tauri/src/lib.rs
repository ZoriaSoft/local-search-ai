//! Tauri boundary. Commands serialize `arsiv-core` types; errors cross the IPC
//! line as `ApiError { code, message }` per docs/API.md.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use arsiv_core::catalog::{DuplicateGroup, FailureInfo, FolderInfo};
use arsiv_core::embed::EmbedConfig;
use arsiv_core::engine::{
    DocumentView, Engine, EngineError, EnginePaths, IndexProgress, OcrLanguageInfo, PageImage, PageMatches, SearchRequest, SearchSort,
    SearchResponse,
};
use arsiv_core::llm::{LlmAnswer, LlmConfig, LlmStatus, QueryTranslation};
use arsiv_core::model::FileKind;
use arsiv_core::pack::PackInfo;
use arsiv_core::rerank::RerankStatus;
use arsiv_core::schedule::FolderSchedule;
use arsiv_core::sync::{FolderSyncMode, SharedManifest, SyncReport};
use arsiv_core::ocr::OcrConfig;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApiError {
    code: String,
    message: String,
}

fn api_error(error: anyhow::Error) -> ApiError {
    let code = error
        .downcast_ref::<EngineError>()
        .map(EngineError::code)
        .unwrap_or("internal");
    ApiError { code: code.to_string(), message: format!("{error:#}") }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        api_error(error)
    }
}

struct AppState {
    engine: Arc<Engine>,
    version: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AppInfo {
    version: &'static str,
    ocr_ready: bool,
    ocr_detail: String,
    pdf_ready: bool,
    pdf_detail: String,
    /// EmbeddingGemma 2 usable → semantic side of the hybrid search is on.
    semantic_ready: bool,
    semantic_detail: String,
    index_dir: String,
    document_count: i64,
}

/// Runs blocking engine work (Tantivy, SQLite, Tesseract probe) on the
/// blocking pool so the IPC thread and the webview never wait on it.
async fn blocking<T, F>(state: &State<'_, AppState>, work: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&Engine) -> Result<T> + Send + 'static,
{
    run_blocking(state.engine.clone(), work).await
}

async fn run_blocking<T, F>(engine: Arc<Engine>, work: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&Engine) -> Result<T> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(move || work(&engine))
        .await
        .map_err(|e| ApiError { code: "internal".into(), message: format!("worker failed: {e}") })?
        .map_err(api_error)
}

#[tauri::command]
async fn app_info(state: State<'_, AppState>) -> Result<AppInfo, ApiError> {
    let version = state.version;
    blocking(&state, move |engine| {
        let (ocr_ready, ocr_detail) = match engine.ocr_status() {
            Ok(detail) => (true, detail),
            Err(detail) => (false, detail),
        };
        let (pdf_ready, pdf_detail) = match engine.pdf_status() {
            Ok(()) => (true, "pdfium ready".into()),
            Err(detail) => (false, detail),
        };
        let (semantic_ready, semantic_detail) = match engine.semantic_status() {
            Ok(detail) => (true, detail),
            Err(detail) => (false, detail),
        };
        Ok(AppInfo {
            version,
            ocr_ready,
            ocr_detail,
            pdf_ready,
            pdf_detail,
            semantic_ready,
            semantic_detail,
            index_dir: engine.index_dir().to_string_lossy().into_owned(),
            document_count: engine.document_count()?,
        })
    })
    .await
}

#[tauri::command]
async fn list_folders(state: State<'_, AppState>) -> Result<Vec<FolderInfo>, ApiError> {
    blocking(&state, |engine| engine.folders()).await
}

/// File kinds from the UI; unknown names are rejected, not ignored.
fn parse_kinds(kinds: &[String]) -> Result<Vec<FileKind>, ApiError> {
    kinds
        .iter()
        .map(|kind| {
            FileKind::parse(kind)
                .ok_or_else(|| ApiError { code: "internal".into(), message: format!("unknown file kind {kind:?}") })
        })
        .collect()
}

/// Adds a folder; with `pack` (an index pack made for this folder on any
/// computer) its stored text is taken over and only changes are read.
#[tauri::command]
async fn add_folder(
    path: String,
    kinds: Option<Vec<String>>,
    pack: Option<String>,
    state: State<'_, AppState>,
) -> Result<FolderInfo, ApiError> {
    // A `\\?\`-prefixed folder would become every file's catalog key and
    // reach Tesseract, which cannot open such paths (see `resource_dir`).
    let path = dunce::simplified(Path::new(&path)).to_string_lossy().into_owned();
    if !Path::new(&path).is_dir() {
        return Err(ApiError { code: "folder_missing".into(), message: path });
    }
    let kinds = kinds.as_deref().map(parse_kinds).transpose()?;
    blocking(&state, move |engine| match pack {
        Some(pack) => engine.add_folder_from_pack(&path, kinds.as_deref(), Path::new(&pack)),
        None => engine.add_folder(&path, kinds.as_deref()),
    })
    .await
}

/// Saves a folder's index pack to `path` (chosen in a save dialog).
#[tauri::command]
async fn export_folder_pack(id: i64, path: String, state: State<'_, AppState>) -> Result<PackInfo, ApiError> {
    let version = state.version;
    blocking(&state, move |engine| engine.export_folder_pack(id, Path::new(&path), version)).await
}

/// What a chosen pack file holds (`pack_invalid` / `pack_unsupported`).
#[tauri::command]
async fn pack_info(path: String, state: State<'_, AppState>) -> Result<PackInfo, ApiError> {
    blocking(&state, move |engine| engine.pack_info(Path::new(&path))).await
}

/// The pack saved inside a folder under its standard name, if any.
#[tauri::command]
async fn find_folder_pack(path: String, state: State<'_, AppState>) -> Result<Option<PackInfo>, ApiError> {
    blocking(&state, move |engine| Ok(engine.find_folder_pack(Path::new(&path)))).await
}

/// Reads `<path>/.zoria-index/manifest.json` if an intranet delta index exists.
#[tauri::command]
async fn find_shared_manifest(path: String, state: State<'_, AppState>) -> Result<Option<SharedManifest>, ApiError> {
    let path = dunce::simplified(Path::new(&path)).to_path_buf();
    blocking(&state, move |engine| engine.find_shared_manifest(&path)).await
}

/// Adds a shared folder in read-only Subscriber mode (never walks/OCRs the share).
#[tauri::command]
async fn add_folder_subscriber(
    path: String,
    kinds: Option<Vec<String>>,
    check_acl: bool,
    state: State<'_, AppState>,
) -> Result<FolderInfo, ApiError> {
    let path = dunce::simplified(Path::new(&path)).to_string_lossy().into_owned();
    let kinds = kinds.as_deref().map(parse_kinds).transpose()?;
    blocking(&state, move |engine| engine.add_folder_subscriber(&path, kinds.as_deref(), check_acl)).await
}

#[tauri::command]
async fn set_folder_sync(
    id: i64,
    mode: FolderSyncMode,
    check_acl: bool,
    state: State<'_, AppState>,
) -> Result<FolderInfo, ApiError> {
    blocking(&state, move |engine| engine.set_folder_sync(id, mode, check_acl)).await
}

#[tauri::command]
async fn publish_folder_sync(id: i64, state: State<'_, AppState>) -> Result<SyncReport, ApiError> {
    let version = state.version;
    blocking(&state, move |engine| engine.publish_folder_sync(id, version)).await
}

#[tauri::command]
async fn sync_folder(id: i64, state: State<'_, AppState>) -> Result<SyncReport, ApiError> {
    blocking(&state, move |engine| engine.sync_folder(id)).await
}

#[tauri::command]
async fn intranet_update_dir(state: State<'_, AppState>) -> Result<Option<String>, ApiError> {
    blocking(&state, |engine| engine.intranet_update_dir()).await
}

#[tauri::command]
async fn set_intranet_update_dir(dir: Option<String>, state: State<'_, AppState>) -> Result<Option<String>, ApiError> {
    blocking(&state, move |engine| engine.set_intranet_update_dir(dir.as_deref())).await
}

#[tauri::command]
async fn list_duplicates(state: State<'_, AppState>) -> Result<Vec<DuplicateGroup>, ApiError> {
    blocking(&state, |engine| engine.duplicates()).await
}

#[tauri::command]
async fn custom_synonyms(state: State<'_, AppState>) -> Result<String, ApiError> {
    blocking(&state, |engine| engine.custom_synonyms()).await
}

#[tauri::command]
async fn set_custom_synonyms(text: String, state: State<'_, AppState>) -> Result<String, ApiError> {
    blocking(&state, move |engine| engine.set_custom_synonyms(&text)).await
}

#[tauri::command]
async fn office_image_ocr(state: State<'_, AppState>) -> Result<bool, ApiError> {
    blocking(&state, |engine| Ok(engine.office_image_ocr())).await
}

#[tauri::command]
async fn set_office_image_ocr(enabled: bool, state: State<'_, AppState>) -> Result<bool, ApiError> {
    blocking(&state, move |engine| engine.set_office_image_ocr(enabled)).await
}

#[tauri::command]
async fn rerank_status(state: State<'_, AppState>) -> Result<RerankStatus, ApiError> {
    blocking(&state, |engine| Ok(engine.rerank_status())).await
}

#[tauri::command]
async fn set_reranker(
    model_dir: Option<String>,
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<RerankStatus, ApiError> {
    blocking(&state, move |engine| engine.set_reranker(model_dir.as_deref(), enabled)).await
}

#[tauri::command]
async fn llm_status(state: State<'_, AppState>) -> Result<LlmStatus, ApiError> {
    blocking(&state, |engine| Ok(engine.llm_status())).await
}

#[tauri::command]
async fn set_llm_config(config: LlmConfig, state: State<'_, AppState>) -> Result<LlmStatus, ApiError> {
    blocking(&state, move |engine| engine.set_llm_config(config)).await
}

#[tauri::command]
async fn summarize_document(
    path: String,
    lang: String,
    state: State<'_, AppState>,
) -> Result<LlmAnswer, ApiError> {
    blocking(&state, move |engine| engine.summarize_document(&path, &lang)).await
}

#[tauri::command]
async fn ask_documents(
    paths: Vec<String>,
    question: String,
    lang: String,
    state: State<'_, AppState>,
) -> Result<LlmAnswer, ApiError> {
    blocking(&state, move |engine| engine.ask_documents(&paths, &question, &lang)).await
}

#[tauri::command]
async fn translate_natural_query(
    prompt: String,
    state: State<'_, AppState>,
) -> Result<QueryTranslation, ApiError> {
    blocking(&state, move |engine| engine.translate_natural_query(&prompt)).await
}

#[tauri::command]
async fn set_folder_kinds(id: i64, kinds: Vec<String>, state: State<'_, AppState>) -> Result<FolderInfo, ApiError> {
    let kinds = parse_kinds(&kinds)?;
    blocking(&state, move |engine| engine.set_folder_kinds(id, &kinds)).await
}

/// Timed updates for a folder; `null` returns it to live watching.
#[tauri::command]
async fn set_folder_schedule(
    id: i64,
    schedule: Option<FolderSchedule>,
    state: State<'_, AppState>,
) -> Result<FolderInfo, ApiError> {
    blocking(&state, move |engine| engine.set_folder_schedule(id, schedule)).await
}

/// Returns at once; the run winds down in the background and reports
/// through `index://progress` (`cancelling`, then `cancelled`).
#[tauri::command]
async fn cancel_indexing(state: State<'_, AppState>) -> Result<bool, ApiError> {
    blocking(&state, |engine| Ok(engine.cancel_indexing())).await
}

#[tauri::command]
async fn remove_folder(id: i64, state: State<'_, AppState>) -> Result<(), ApiError> {
    blocking(&state, move |engine| engine.remove_folder(id)).await
}

#[tauri::command]
async fn reindex(folder_id: Option<i64>, state: State<'_, AppState>) -> Result<(), ApiError> {
    blocking(&state, move |engine| engine.reindex(folder_id)).await
}

/// "Şimdi tamamla": finish the pending semantic index (embedding backfill).
#[tauri::command]
async fn complete_embeddings(state: State<'_, AppState>) -> Result<(), ApiError> {
    blocking(&state, |engine| engine.complete_embeddings()).await
}

/// Document language for scanned pages (Settings page).
#[tauri::command]
async fn ocr_language(state: State<'_, AppState>) -> Result<OcrLanguageInfo, ApiError> {
    blocking(&state, |engine| engine.ocr_language()).await
}

/// Saves the document language; scans read with another one are read again
/// in the background.
#[tauri::command]
async fn set_ocr_language(language: String, state: State<'_, AppState>) -> Result<OcrLanguageInfo, ApiError> {
    blocking(&state, move |engine| engine.set_ocr_language(&language)).await
}

#[tauri::command]
fn index_status(state: State<'_, AppState>) -> IndexProgress {
    state.engine.progress()
}

#[tauri::command]
async fn list_failures(folder_id: Option<i64>, state: State<'_, AppState>) -> Result<Vec<FailureInfo>, ApiError> {
    blocking(&state, move |engine| engine.failures(folder_id)).await
}

/// "Tekrar dene": read unreadable / partly read files again now.
#[tauri::command]
async fn retry_failures(folder_id: Option<i64>, state: State<'_, AppState>) -> Result<usize, ApiError> {
    blocking(&state, move |engine| engine.retry_failures(folder_id)).await
}

#[tauri::command]
async fn search(request: SearchRequestInput, state: State<'_, AppState>) -> Result<SearchResponse, ApiError> {
    let request = SearchRequest {
        query: request.query,
        kinds: request.kinds.into_iter().filter_map(|k| FileKind::parse(&k)).collect(),
        modified_after: request.modified_after,
        modified_before: request.modified_before,
        min_size: request.min_size,
        max_size: request.max_size,
        folder_id: request.folder_id,
        sort: request.sort.as_deref().and_then(SearchSort::parse).unwrap_or_default(),
        limit: request.limit,
        offset: request.offset,
    };
    blocking(&state, move |engine| engine.search(&request)).await
}

/// "Dışa aktar": every result of the search (in the chosen order) to an
/// Excel or CSV file the user picked. Returns the number of rows written.
#[tauri::command]
async fn export_results(
    request: SearchRequestInput,
    format: String,
    path: String,
    labels: arsiv_core::export::ExportLabels,
    state: State<'_, AppState>,
) -> Result<usize, ApiError> {
    let format = arsiv_core::export::ExportFormat::parse(&format).unwrap_or(arsiv_core::export::ExportFormat::Xlsx);
    let request = SearchRequest {
        query: request.query,
        kinds: request.kinds.into_iter().filter_map(|k| FileKind::parse(&k)).collect(),
        modified_after: request.modified_after,
        modified_before: request.modified_before,
        min_size: request.min_size,
        max_size: request.max_size,
        folder_id: request.folder_id,
        sort: request.sort.as_deref().and_then(SearchSort::parse).unwrap_or_default(),
        limit: request.limit,
        offset: 0,
    };
    blocking(&state, move |engine| engine.export_results(&request, format, &labels, std::path::Path::new(&path))).await
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchRequestInput {
    query: String,
    kinds: Vec<String>,
    modified_after: Option<i64>,
    modified_before: Option<i64>,
    limit: usize,
    offset: usize,
    #[serde(default)]
    min_size: Option<i64>,
    #[serde(default)]
    max_size: Option<i64>,
    #[serde(default)]
    folder_id: Option<i64>,
    #[serde(default)]
    sort: Option<String>,
}

#[tauri::command]
async fn get_document(path: String, query: String, state: State<'_, AppState>) -> Result<DocumentView, ApiError> {
    blocking(&state, move |engine| engine.document(&path, &query)).await
}

#[tauri::command]
async fn get_page_image(path: String, page: usize, width: u32, state: State<'_, AppState>) -> Result<PageImage, ApiError> {
    blocking(&state, move |engine| engine.page_image(&path, page, width)).await
}

/// Boxes of the words that match `query` on a scanned page (fractions of
/// the page image), for the marks drawn over the "Sayfa" view.
#[tauri::command]
async fn get_page_matches(path: String, page: usize, query: String, state: State<'_, AppState>) -> Result<PageMatches, ApiError> {
    blocking(&state, move |engine| engine.page_matches(&path, page, &query)).await
}

/// Opens the file inside an archive that `page` of its preview comes from,
/// from a read-only copy, in the file's default program.
#[tauri::command]
async fn open_archive_member(path: String, page: usize, state: State<'_, AppState>, app: AppHandle) -> Result<(), ApiError> {
    use tauri_plugin_opener::OpenerExt;
    let copy = blocking(&state, move |engine| engine.extract_archive_member(&path, page)).await?;
    app.opener()
        .open_path(copy.to_string_lossy().into_owned(), None::<&str>)
        .map_err(|e| ApiError { code: "internal".into(), message: e.to_string() })
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct UpdateInfo {
    /// False when the build carries no updater public key: checks are off.
    enabled: bool,
    available: bool,
    version: Option<String>,
    notes: Option<String>,
}

/// `plugins.updater.pubkey` from tauri.conf.json, when set. The public key is
/// not secret; the private signing key never enters the repo (README).
fn updater_pubkey(config: &tauri::Config) -> Option<String> {
    config
        .plugins
        .0
        .get("updater")
        .and_then(|updater| updater.get("pubkey"))
        .and_then(|key| key.as_str())
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
}

fn updater_error(error: impl std::fmt::Display) -> ApiError {
    ApiError { code: "update_failed".into(), message: error.to_string() }
}

#[tauri::command]
async fn check_update(app: AppHandle, state: State<'_, AppState>) -> Result<UpdateInfo, ApiError> {
    // Prefer configured intranet folder (`\\server\share\latest.json`) for
    // air-gapped networks so we never attempt external DNS/HTTPS calls.
    let version = state.version;
    let intranet = blocking(&state, move |engine| {
        let Some(dir) = engine.intranet_update_dir()? else { return Ok(None) };
        let found = arsiv_core::sync::check_intranet_update(Path::new(&dir), version)?;
        Ok(Some(found))
    })
    .await?;
    if let Some(found) = intranet {
        return Ok(UpdateInfo {
            enabled: true,
            available: found.is_some(),
            version: found.as_ref().map(|(m, _)| m.version.clone()),
            notes: found.and_then(|(m, _)| m.notes),
        });
    }
    if updater_pubkey(app.config()).is_none() {
        return Ok(UpdateInfo::default());
    }
    use tauri_plugin_updater::UpdaterExt;
    let update = app.updater().map_err(updater_error)?.check().await.map_err(updater_error)?;
    Ok(UpdateInfo {
        enabled: true,
        available: update.is_some(),
        version: update.as_ref().map(|u| u.version.clone()),
        notes: update.and_then(|u| u.body),
    })
}

/// Downloads/stages, verifies (signature or SHA-256) and installs the pending
/// update, then restarts. On Windows the installer runs in passive mode.
#[tauri::command]
async fn install_update(app: AppHandle, state: State<'_, AppState>) -> Result<(), ApiError> {
    let version = state.version;
    let staged_intranet = blocking(&state, move |engine| {
        let Some(dir) = engine.intranet_update_dir()? else { return Ok(None) };
        let Some((manifest, installer)) = arsiv_core::sync::check_intranet_update(Path::new(&dir), version)? else {
            return Err(EngineError::new("update_failed", "no update available"));
        };
        let scratch = std::env::temp_dir().join("Zoria Arşiv").join("update");
        let staged = arsiv_core::sync::stage_intranet_update(&installer, &manifest.sha256, &scratch)
            .map_err(|e| EngineError::new("update_failed", format!("{e:#}")))?;
        Ok(Some(staged))
    })
    .await?;
    if let Some(installer) = staged_intranet {
        std::process::Command::new(&installer)
            .arg("/S")
            .spawn()
            .map_err(updater_error)?;
        app.exit(0);
        return Ok(());
    }
    if updater_pubkey(app.config()).is_none() {
        return Err(updater_error("updates are disabled in this build"));
    }
    use tauri_plugin_updater::UpdaterExt;
    let update = app
        .updater()
        .map_err(updater_error)?
        .check()
        .await
        .map_err(updater_error)?
        .ok_or_else(|| updater_error("no update available"))?;
    update.download_and_install(|_, _| {}, || {}).await.map_err(updater_error)?;
    app.restart()
}

/// A file that was moved or deleted since it was indexed: say so
/// ("Dosya artık bulunamıyor") instead of "Beklenmeyen bir hata".
fn ensure_exists(path: &str) -> Result<(), ApiError> {
    if Path::new(path).exists() {
        Ok(())
    } else {
        Err(ApiError { code: "file_missing".into(), message: path.to_string() })
    }
}

#[tauri::command]
async fn open_path(path: String, app: AppHandle) -> Result<(), ApiError> {
    use tauri_plugin_opener::OpenerExt;
    ensure_exists(&path)?;
    app.opener()
        .open_path(&path, None::<&str>)
        .map_err(|e| ApiError { code: "internal".into(), message: e.to_string() })
}

#[tauri::command]
async fn reveal_path(path: String, app: AppHandle) -> Result<(), ApiError> {
    use tauri_plugin_opener::OpenerExt;
    ensure_exists(&path)?;
    app.opener()
        .reveal_item_in_dir(&path)
        .map_err(|e| ApiError { code: "internal".into(), message: e.to_string() })
}

/// Legal texts bundled with the app for the About page: third-party license
/// notices (generated by `scripts/gen-notices.py`), the path of their
/// plain-text copy so the user can open it in any editor, the app's own
/// terms of use in Turkish and English (the installer shows both), and its
/// Apache-2.0 license.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Notices {
    json: String,
    file: String,
    terms: String,
    terms_en: String,
    license: String,
}

fn read_text(path: &Path) -> Result<String, ApiError> {
    Ok(std::fs::read_to_string(path)
        .map_err(|e| ApiError { code: "file_missing".into(), message: format!("{}: {e}", path.display()) })?
        .trim_start_matches('\u{feff}')
        .to_owned())
}

#[tauri::command]
async fn third_party_notices(app: AppHandle) -> Result<Notices, ApiError> {
    let dir = resource_dir(&app, "licenses").ok_or_else(|| ApiError {
        code: "file_missing".into(),
        message: "licenses".into(),
    })?;
    tauri::async_runtime::spawn_blocking(move || {
        let file = dir.join("THIRD_PARTY_NOTICES.txt").to_string_lossy().into_owned();
        Ok(Notices {
            json: read_text(&dir.join("third-party.json"))?,
            file,
            terms: read_text(&dir.join("KULLANIM_KOSULLARI.txt"))?,
            terms_en: read_text(&dir.join("TERMS.txt"))?,
            license: read_text(&dir.join("LICENSE.txt"))?,
        })
    })
    .await
    .map_err(|e| ApiError { code: "internal".into(), message: e.to_string() })?
}

/// Resource directory candidates for bundled binaries, then PATH fallback.
fn resource_dir(app: &AppHandle, name: &str) -> Option<PathBuf> {
    if let Ok(dir) = app.path().resource_dir() {
        let candidate = dir.join(name);
        if candidate.is_dir() {
            // Strip Windows `\\?\` verbatim prefix: tesseract.exe is a C binary
            // and cannot open `\\?\`-prefixed tessdata paths.
            return Some(dunce::simplified(&candidate).to_path_buf());
        }
    }
    // Dev builds: `<repo>/resources/<name>` relative to the binary target dir.
    if let Ok(exe) = std::env::current_exe() {
        for up in [3usize, 4, 5] {
            let mut base = exe.clone();
            for _ in 0..up {
                if !base.pop() {
                    break;
                }
            }
            let candidate = base.join("resources").join(name);
            if candidate.is_dir() {
                return Some(dunce::simplified(&candidate).to_path_buf());
            }
        }
    }
    None
}

fn ocr_config(app: &AppHandle) -> OcrConfig {
    let binary_name = if cfg!(windows) { "tesseract.exe" } else { "tesseract" };
    let binary = resource_dir(app, "bin")
        .map(|dir| dir.join(binary_name))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(binary_name));
    let tessdata = resource_dir(app, "tessdata")
        .unwrap_or_else(|| PathBuf::from("/usr/share/tesseract-ocr/5/tessdata"));
    OcrConfig { binary, tessdata, language: "tur".into(), timeout: Duration::from_secs(120), threads: 1 }
}

/// Semantic pieces under `resources/`: `ort/` holds the ONNX Runtime
/// library, `models/` the EmbeddingGemma 2 ONNX export + tokenizer.
/// Missing directories keep `None` — search stays pure BM25.
fn embed_config(app: &AppHandle) -> Option<EmbedConfig> {
    let runtime = resource_dir(app, "ort")?;
    let models = resource_dir(app, "models")?;
    Some(EmbedConfig { runtime, models })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let context = tauri::generate_context!();
    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init());
    // Without a configured public key the updater is not even registered.
    if updater_pubkey(context.config()).is_some() {
        builder = builder.plugin(tauri_plugin_updater::Builder::new().build());
    }
    builder
        .setup(|app| {
            let handle = app.handle().clone();
            // Portable mode: if `portable.flag` sits next to the executable,
            // keep all catalog/index data in `<exe_dir>/data` (ideal for GPO-
            // restricted corporate workstations).
            let portable_dir = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf))
                .filter(|dir| dir.join("portable.flag").is_file())
                .map(|dir| dunce::simplified(&dir).join("data"));
            let data_dir = match portable_dir {
                Some(dir) => dir,
                None => dunce::simplified(
                    &handle.path().app_data_dir().map_err(|e| anyhow::anyhow!("app_data_dir: {e}"))?,
                )
                .join("index"),
            };
            let pdfium_dir = resource_dir(&handle, "pdfium").unwrap_or_else(|| PathBuf::from("."));
            let progress_handle = handle.clone();
            let changed_handle = handle.clone();
            let engine = Engine::open(
                EnginePaths {
                    data_dir,
                    pdfium_dir,
                    ocr: ocr_config(&handle),
                    ocr_jobs: 0,
                    // Lab: R@10 +0.006 (13 queries better, 1 worse), OCR
                    // confidence up (deskew).
                    deskew: true,
                    embed: embed_config(&handle),
                },
                Arc::new(move |p: &IndexProgress| {
                    let _ = progress_handle.emit("index://progress", p);
                }),
                Arc::new(move |count: i64| {
                    let _ = changed_handle.emit("index://changed", serde_json::json!({ "documentCount": count }));
                }),
            )?;
            engine.start_scheduler()?;
            app.manage(AppState { engine, version: env!("CARGO_PKG_VERSION") });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app_info,
            list_folders,
            add_folder,
            export_folder_pack,
            pack_info,
            find_folder_pack,
            find_shared_manifest,
            add_folder_subscriber,
            set_folder_sync,
            publish_folder_sync,
            sync_folder,
            intranet_update_dir,
            set_intranet_update_dir,
            list_duplicates,
            custom_synonyms,
            set_custom_synonyms,
            office_image_ocr,
            set_office_image_ocr,
            rerank_status,
            set_reranker,
            llm_status,
            set_llm_config,
            summarize_document,
            ask_documents,
            translate_natural_query,
            set_folder_kinds,
            set_folder_schedule,
            cancel_indexing,
            remove_folder,
            reindex,
            complete_embeddings,
            ocr_language,
            set_ocr_language,
            index_status,
            list_failures,
            retry_failures,
            search,
            export_results,
            get_document,
            get_page_image,
            get_page_matches,
            open_archive_member,
            check_update,
            install_update,
            open_path,
            reveal_path,
            third_party_notices,
        ])
        .build(context)
        .expect("zoria-arsiv failed to build")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                if let Some(state) = app.try_state::<AppState>() {
                    state.engine.stop_llm();
                }
                Engine::cleanup_archive_temp_copies();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Command bodies run on the blocking pool, never on the IPC caller's thread.
    #[test]
    fn engine_work_runs_off_the_calling_thread() {
        let dir = std::env::temp_dir().join(format!("arsiv-blocking-{}", std::process::id()));
        let engine = Engine::open(
            EnginePaths {
                data_dir: dir.clone(),
                pdfium_dir: dir.join("no-pdfium"),
                ocr: OcrConfig {
                    binary: dir.join("no-tesseract"),
                    tessdata: dir.join("no-tessdata"),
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
        let caller = std::thread::current().id();
        let (worker, count) = tauri::async_runtime::block_on(run_blocking(engine, |engine| {
            Ok((std::thread::current().id(), engine.document_count()?))
        }))
        .unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
        assert_ne!(worker, caller);
        assert_eq!(count, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn updates_stay_off_until_a_public_key_is_configured() {
        let config: tauri::Config = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        // The repo ships without a key: the updater must not be registered.
        assert_eq!(updater_pubkey(&config), None);
        let updater = &config.plugins.0["updater"];
        let endpoint = updater["endpoints"][0].as_str().unwrap();
        assert!(endpoint.starts_with("https://github.com/ZoriaSoft/local-search-ai/releases/"), "{endpoint}");
        assert!(endpoint.ends_with("/latest.json"), "{endpoint}");
        assert_ne!(config.bundle.create_updater_artifacts, tauri::utils::config::Updater::Bool(true));

        let mut keyed = config.clone();
        keyed.plugins.0.insert("updater".into(), serde_json::json!({ "pubkey": "  dW50cnVzdGVk  ", "endpoints": [] }));
        assert_eq!(updater_pubkey(&keyed).as_deref(), Some("dW50cnVzdGVk"));
    }

    /// The installer shows both terms texts; its file must be exactly the
    /// English and Turkish files (which the About page shows) joined.
    #[test]
    fn installer_terms_are_the_english_and_turkish_terms_joined() {
        let strip = |t: &'static str| t.trim_start_matches('\u{feff}').to_string();
        let en = strip(include_str!("../../resources/licenses/TERMS.txt"));
        let tr = strip(include_str!("../../resources/licenses/KULLANIM_KOSULLARI.txt"));
        let installer = strip(include_str!("../../resources/licenses/INSTALLER_TERMS.txt"));
        let separator = format!("\r\n{}\r\n\r\n", "-".repeat(72));
        assert_eq!(installer, format!("{en}{separator}{tr}"));
        assert!(en.contains("Apache License, Version 2.0") && tr.contains("Apache Lisansı 2.0"));
        let config: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(config["bundle"]["licenseFile"], "../resources/licenses/INSTALLER_TERMS.txt");
        assert_eq!(config["bundle"]["resources"]["../LICENSE"], "licenses/LICENSE.txt");
    }

    /// Release bundles must not ship the web inspector: `devtools` stays an
    /// opt-in crate feature, never a default feature of the tauri dependency.
    #[test]
    fn devtools_is_not_a_default_tauri_feature() {
        let manifest = include_str!("../Cargo.toml");
        let tauri_line = manifest
            .lines()
            .find(|l| l.trim_start().starts_with("tauri = "))
            .expect("tauri dependency line");
        assert!(!tauri_line.contains("devtools"), "{tauri_line}");
        assert!(manifest.contains("devtools = [\"tauri/devtools\"]"));
    }
}
