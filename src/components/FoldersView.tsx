import { useRef, useState } from "react";

import type { Backend } from "../api/client";
import { toApiError } from "../api/client";
import type { DuplicateGroup, FileKind, FolderInfo, FolderSchedule, FolderSyncMode, IndexProgress } from "../api/types";
import { t } from "../i18n";
import { formatCount, formatDateTime, formatSize } from "../lib/format";
import { holdRatio, progressRatio, type ShownRatio } from "../lib/progress";
import { AlertIcon, CheckIcon, FolderIcon, FolderPlusIcon, RefreshIcon, WarnIcon } from "./Icons";
import { KindPicker, kindSummary } from "./KindPicker";
import { ScheduleEditor, scheduleSummary } from "./ScheduleEditor";

interface Props {
  backend: Backend;
  folders: FolderInfo[];
  progress: IndexProgress;
  semantic: boolean; // the model loaded: the bar also counts the semantic index
  issueCount: number;
  onAddFolder: () => void;
  /** Folders picked and being added: shown at once, before the backend answers. */
  adding: string[];
  /** Of `adding`, folders taking over a ready index. */
  importing: string[];
  onFoldersChanged: () => void;
  onShowIssues: () => void;
  onError: (message: string) => void;
}


/** Folder management: the running scan, then one row per watched folder. */
export function FoldersView({ backend, folders, adding, importing, progress, semantic, issueCount, onAddFolder, onFoldersChanged, onShowIssues, onError }: Props) {
  // Folder whose kinds are being edited, and the unsaved choice.
  const [editing, setEditing] = useState<{ id: number; kinds: FileKind[] } | null>(null);
  // Folder whose update timing is being edited.
  const [scheduling, setScheduling] = useState<number | null>(null);
  // Folder whose intranet sharing role is being edited.
  const [syncEditing, setSyncEditing] = useState<{ id: number; mode: FolderSyncMode; checkAcl: boolean } | null>(null);
  const [syncBusy, setSyncBusy] = useState<number | null>(null);
  const [syncNotice, setSyncNotice] = useState<{ id: number; text: string } | null>(null);
  const [duplicates, setDuplicates] = useState<DuplicateGroup[] | null>(null);
  const [dupLoading, setDupLoading] = useState(false);
  const busy = progress.phase !== "idle";
  // Bar fill: both stages, never moving back within a run.
  const shown = useRef<ShownRatio | null>(null);
  shown.current = busy ? holdRatio(shown.current, progress.startedAt, progressRatio(progress, semantic)) : null;
  const ratio = shown.current?.ratio ?? 0;

  const fail = (error: unknown) => onError(t.errors[toApiError(error).code]);

  // Folders being removed: their rows dim at once and lose their buttons.
  const [removing, setRemoving] = useState<Set<number>>(() => new Set());
  const remove = async (folder: FolderInfo) => {
    if (!window.confirm(t.index.removeConfirm(folder.path))) return;
    setRemoving((current) => new Set(current).add(folder.id));
    try {
      await backend.removeFolder(folder.id);
    } catch (error) {
      fail(error);
    } finally {
      setRemoving((current) => {
        const next = new Set(current);
        next.delete(folder.id);
        return next;
      });
      onFoldersChanged();
    }
  };

  const reindex = (id: number | null) => backend.reindex(id).catch(fail);

  // "Dizini paylaş": the folder being saved, then the last saved one's result.
  const [sharing, setSharing] = useState<number | null>(null);
  const [shared, setShared] = useState<{ id: number; files: number } | null>(null);
  const share = async (folder: FolderInfo) => {
    setShared(null);
    setSharing(folder.id);
    try {
      const pack = await backend.exportFolderPack(folder.id, folder.path);
      if (pack) setShared({ id: folder.id, files: pack.fileCount });
    } catch (error) {
      fail(error);
    } finally {
      setSharing(null);
    }
  };

  // "Şimdi tamamla" after a cancel: only semantic indexes left → embed them
  // now; unread files (or nothing known) → a rescan, which embeds after.
  const unread = progress.unread ?? 0;
  const pendingEmbed = progress.pendingEmbed ?? 0;
  const complete = () => (unread > 0 || pendingEmbed === 0 ? reindex(null) : backend.completeEmbeddings().catch(fail));

  // Returns at once; the run reports `cancelling`, then `cancelled`, via progress events.
  const cancel = () => backend.cancelIndexing().catch(fail);

  const saveKinds = async (folder: FolderInfo, kinds: FileKind[]) => {
    const dropped = folder.kinds.filter((k) => !kinds.includes(k));
    if (dropped.length > 0 && !window.confirm(t.kinds.removeWarning(dropped.map((k) => t.kind[k])))) return;
    try {
      await backend.setFolderKinds(folder.id, kinds);
      setEditing(null);
      onFoldersChanged();
    } catch (error) {
      fail(error);
    }
  };

  const saveSchedule = async (folder: FolderInfo, schedule: FolderSchedule | null) => {
    try {
      await backend.setFolderSchedule(folder.id, schedule);
      setScheduling(null);
      onFoldersChanged();
    } catch (error) {
      fail(error);
    }
  };

  const saveSync = async (folder: FolderInfo, mode: FolderSyncMode, checkAcl: boolean) => {
    setSyncNotice(null);
    try {
      await backend.setFolderSync(folder.id, mode, checkAcl);
      setSyncEditing(null);
      onFoldersChanged();
    } catch (error) {
      fail(error);
    }
  };

  const runSyncAction = async (folder: FolderInfo) => {
    setSyncNotice(null);
    setSyncBusy(folder.id);
    try {
      const report =
        folder.syncMode === "publisher"
          ? await backend.publishFolderSync(folder.id)
          : await backend.syncFolder(folder.id);
      const text = report.upToDate
        ? t.sync.upToDate(report.revision)
        : report.mode === "publisher"
          ? t.sync.published(report.revision, report.upserted, report.deleted)
          : t.sync.synced(report.revision, report.upserted, report.deleted);
      setSyncNotice({ id: folder.id, text });
      onFoldersChanged();
    } catch (error) {
      fail(error);
    } finally {
      setSyncBusy(null);
    }
  };

  // Two stages, told apart: text read (keyword search works) and the
  // semantic index (embedding), which can trail far behind.
  const listing = progress.phase === "scanning" && (progress.found ?? 0) > 0;
  const showText = progress.phase !== "embedding" && progress.phase !== "scanning" && progress.total > 0;
  const showEmbed = (progress.embedTotal ?? 0) > 0;
  // The chunk/seconds line stays apart from the path: the path line is
  // right-to-left (ellipsis on the left), which garbled "0 / 3" into "3 / 0".
  const embedDetail =
    (progress.phase === "embedding" || progress.phase === "indexing") && progress.embeddingElapsedSecs != null
      ? t.index.embeddingDetail(progress.chunksDone ?? 0, progress.chunksTotal ?? null, progress.embeddingElapsedSecs)
      : null;

  return (
    <div className="page-view">
      <header className="page-header">
        <div>
          <h1>{t.folders.title}</h1>
          <p>{t.folders.lead}</p>
        </div>
        <div className="page-actions">
          {folders.length > 0 && (
            <button
              className="btn"
              disabled={dupLoading}
              onClick={() => {
                if (duplicates !== null) {
                  setDuplicates(null);
                  return;
                }
                setDupLoading(true);
                void backend
                  .listDuplicates()
                  .then((groups) => setDuplicates(groups))
                  .catch(fail)
                  .finally(() => setDupLoading(false));
              }}
            >
              {duplicates !== null ? t.folders.duplicatesHide : t.folders.duplicatesToggle}
            </button>
          )}
          {folders.length > 0 && (
            <button className="btn" onClick={() => reindex(null)} disabled={busy}>
              <RefreshIcon size={15} /> {t.index.reindexAll}
            </button>
          )}
          <button className="btn primary" onClick={onAddFolder}>
            <FolderPlusIcon size={15} /> {t.index.add}
          </button>
        </div>
      </header>

      {busy && (
        <section className="panel progress" role="status" aria-live="polite">
          <div className="progress-head">
            <span className="spinner" aria-hidden="true" />
            <strong>{progress.cancelling ? t.index.cancelling : t.index.phase[progress.phase]}</strong>
            <span className="progress-pct">%{Math.round(ratio * 100)}</span>
          </div>
          <div className="progress-bar" aria-hidden="true">
            <div style={{ transform: `scaleX(${ratio})` }} />
          </div>
          {(listing || showText || showEmbed) && (
            <dl className="progress-stages">
              {listing && (
                <>
                  <div>
                    <dt>{t.index.foundStage}</dt>
                    <dd>{formatCount(progress.found ?? 0)}</dd>
                  </div>
                  <div>
                    <dt>{t.index.queuedStage}</dt>
                    <dd>{formatCount(progress.queued ?? 0)}</dd>
                  </div>
                </>
              )}
              {showText && (
                <div>
                  <dt>{t.index.textStage}</dt>
                  <dd>{t.index.progress(Math.max(progress.textDone ?? 0, progress.done), progress.total)}</dd>
                </div>
              )}
              {showEmbed && (
                <div>
                  <dt>{t.index.embedStage}</dt>
                  <dd>{t.index.progress(progress.embedDone ?? 0, progress.embedTotal ?? 0)}</dd>
                </div>
              )}
              {embedDetail && (
                <div>
                  <dt>{t.index.embedDetailLabel}</dt>
                  <dd>{embedDetail}</dd>
                </div>
              )}
            </dl>
          )}
          {progress.current && (
            <div className="progress-file" title={progress.current}>
              <bdi>{progress.current}</bdi>
            </div>
          )}
          <div className="progress-actions">
            {!progress.cancelling && (
              <button className="btn small" onClick={cancel} title={t.index.cancelHelp}>
                {t.index.cancel}
              </button>
            )}
          </div>
        </section>
      )}

      {!busy && progress.cancelled && (
        <div className="notice block" role="status">
          <WarnIcon size={15} />
          <span>
            <strong>{t.index.cancelled}.</strong>{" "}
            {unread > 0 || pendingEmbed > 0 ? t.index.stoppedDetail(unread, pendingEmbed) : t.index.cancelledHelp}
          </span>
          <button className="btn small" onClick={complete}>
            <RefreshIcon size={14} /> {t.index.resume}
          </button>
        </div>
      )}

      {issueCount > 0 && !busy && (
        <div className="notice bad block" role="status">
          <AlertIcon size={15} />
          <span>{t.folders.issues(issueCount)}</span>
          <button className="btn small" onClick={onShowIssues}>
            {t.folders.showIssues}
          </button>
        </div>
      )}

      <section className="panel table" aria-label={t.folders.title}>
        <div className="table-head folder-grid" aria-hidden="true">
          <span>{t.folders.columns.folder}</span>
          <span>{t.folders.columns.files}</span>
          <span>{t.folders.columns.status}</span>
          <span>{t.folders.columns.lastScan}</span>
          <span />
        </div>
        {folders.length === 0 && adding.length === 0 && <p className="table-empty">{t.folders.empty}</p>}
        {folders.map((folder) => {
          const pending = folder.pendingEmbedCount ?? 0;
          const problems = folder.failedCount + folder.partialCount;
          if (removing.has(folder.id)) return <PendingRow key={folder.id} path={folder.path} label={t.folders.removing} />;
          return (
            <div className="table-row" key={folder.id}>
              <div className="folder-grid">
                <div className="cell-folder">
                  <FolderIcon size={16} />
                  <div>
                    <div className="folder-path" title={folder.path}>
                      <bdi>{folder.path}</bdi>
                    </div>
                    <div className="folder-kinds">{kindSummary(folder.kinds)}</div>
                    <div className="folder-kinds">{scheduleSummary(folder.schedule)}</div>
                  </div>
                </div>
                <div className="num">
                  {formatCount(folder.indexedCount)}
                  <span className="muted"> / {formatCount(folder.fileCount)}</span>
                </div>
                <div className="cell-status">
                  {folder.missing ? (
                    <span className="tag bad">{t.index.missing}</span>
                  ) : problems > 0 ? (
                    <button className="tag bad link" onClick={onShowIssues}>
                      {t.folders.problemTag(problems)}
                    </button>
                  ) : (
                    <span className="tag ok">
                      <CheckIcon size={12} /> {t.folders.healthy}
                    </span>
                  )}
                  {folder.lowConfidenceCount > 0 && <span className="tag warn">{t.index.low(folder.lowConfidenceCount)}</span>}
                  {folder.syncMode === "publisher" && (
                    <span className="tag info">{t.sync.badgePublisher(folder.syncRevision ?? 0)}</span>
                  )}
                  {folder.syncMode === "subscriber" && (
                    <span className="tag info">{t.sync.badgeSubscriber(folder.syncRevision ?? 0)}</span>
                  )}
                  {!busy && pending > 0 && <span className="tag">{t.index.pendingEmbed(pending)}</span>}
                </div>
                <div className="muted">{folder.lastScan ? formatDateTime(folder.lastScan) : t.index.neverScanned}</div>
                <div className="row-actions">
                  {folder.syncMode === "subscriber" ? (
                    <button
                      className="btn small primary"
                      onClick={() => void runSyncAction(folder)}
                      disabled={busy || syncBusy !== null}
                    >
                      {syncBusy === folder.id ? t.sync.working : t.sync.syncNow}
                    </button>
                  ) : (
                    <button className="btn small" onClick={() => reindex(folder.id)} disabled={busy}>
                      {t.index.reindex}
                    </button>
                  )}
                  {folder.syncMode === "publisher" && (
                    <button
                      className="btn small"
                      onClick={() => void runSyncAction(folder)}
                      disabled={busy || syncBusy !== null || folder.indexedCount === 0}
                    >
                      {syncBusy === folder.id ? t.sync.working : t.sync.publishNow}
                    </button>
                  )}
                  <button
                    className="btn small"
                    onClick={() => {
                      setScheduling(null);
                      setSyncEditing(null);
                      setEditing(editing?.id === folder.id ? null : { id: folder.id, kinds: folder.kinds });
                    }}
                  >
                    {t.kinds.edit}
                  </button>
                  {folder.syncMode !== "subscriber" && (
                    <button
                      className="btn small"
                      onClick={() => {
                        setEditing(null);
                        setSyncEditing(null);
                        setScheduling(scheduling === folder.id ? null : folder.id);
                      }}
                    >
                      {t.schedule.edit}
                    </button>
                  )}
                  <button
                    className="btn small"
                    onClick={() => {
                      setEditing(null);
                      setScheduling(null);
                      setSyncEditing(
                        syncEditing?.id === folder.id
                          ? null
                          : { id: folder.id, mode: folder.syncMode ?? "local", checkAcl: Boolean(folder.syncCheckAcl) },
                      );
                    }}
                  >
                    {t.sync.edit}
                  </button>
                  <button
                    className="btn small"
                    onClick={() => void share(folder)}
                    disabled={sharing !== null || folder.indexedCount === 0}
                    title={t.pack.shareHelp}
                  >
                    {sharing === folder.id ? t.pack.sharing : t.pack.share}
                  </button>
                  <button className="btn small quiet-danger" onClick={() => remove(folder)}>
                    {t.index.remove}
                  </button>
                </div>
              </div>
              {syncNotice?.id === folder.id && (
                <div className="notice ok" role="status">
                  <CheckIcon size={14} />
                  <span>{syncNotice.text}</span>
                </div>
              )}
              {syncEditing?.id === folder.id && (
                <form
                  className="kind-editor"
                  onSubmit={(event) => {
                    event.preventDefault();
                    void saveSync(folder, syncEditing.mode, syncEditing.checkAcl);
                  }}
                >
                  <p className="settings-help" style={{ paddingTop: 0 }}>{t.sync.title}</p>
                  <div className="option-list">
                    {(["local", "publisher", "subscriber"] as const).map((mode) => (
                      <label key={mode} className="option">
                        <input
                          type="radio"
                          name={`sync-mode-${folder.id}`}
                          value={mode}
                          checked={syncEditing.mode === mode}
                          onChange={() => setSyncEditing({ ...syncEditing, mode })}
                        />
                        <span className="option-text">
                          <span className="option-title">{t.sync.modes[mode].title}</span>
                          <span className="option-help">{t.sync.modes[mode].help}</span>
                        </span>
                      </label>
                    ))}
                  </div>
                  {syncEditing.mode === "publisher" && (
                    <div className="notice" style={{ marginTop: 8 }}>
                      <WarnIcon size={14} />
                      <span>{t.sync.aclWarning}</span>
                    </div>
                  )}
                  {syncEditing.mode === "subscriber" && (
                    <div style={{ marginTop: 8 }}>
                      <label style={{ display: "flex", gap: 8, alignItems: "center", fontSize: 12.5 }}>
                        <input
                          type="checkbox"
                          checked={syncEditing.checkAcl}
                          onChange={(e) => setSyncEditing({ ...syncEditing, checkAcl: e.target.checked })}
                        />
                        <span>{t.sync.aclCheck}</span>
                      </label>
                      <p className="pack-note" style={{ marginTop: 4 }}>{t.sync.noManifestHelp}</p>
                    </div>
                  )}
                  <div className="form-actions" style={{ marginTop: 10 }}>
                    <button type="button" className="btn small" onClick={() => setSyncEditing(null)}>
                      {t.kinds.cancel}
                    </button>
                    <button type="submit" className="btn small primary">
                      {t.kinds.save}
                    </button>
                  </div>
                </form>
              )}
              {shared?.id === folder.id && (
                <div className="notice ok" role="status">
                  <CheckIcon size={14} />
                  <span>{t.pack.shared(formatCount(shared.files))}</span>
                </div>
              )}
              {folder.missing && (
                <div className="notice bad">
                  <WarnIcon size={14} />
                  <span>{t.index.missingHelp}</span>
                </div>
              )}
              {scheduling === folder.id && (
                <ScheduleEditor
                  value={folder.schedule ?? null}
                  onSave={(schedule) => void saveSchedule(folder, schedule)}
                  onCancel={() => setScheduling(null)}
                />
              )}
              {editing?.id === folder.id && (
                <form
                  className="kind-editor"
                  onSubmit={(event) => {
                    event.preventDefault();
                    if (editing.kinds.length > 0) void saveKinds(folder, editing.kinds);
                  }}
                >
                  <KindPicker value={editing.kinds} onChange={(kinds) => setEditing({ id: folder.id, kinds })} />
                  <div className="form-actions">
                    <button type="button" className="btn small" onClick={() => setEditing(null)}>
                      {t.kinds.cancel}
                    </button>
                    <button type="submit" className="btn small primary" disabled={editing.kinds.length === 0}>
                      {t.kinds.save}
                    </button>
                  </div>
                </form>
              )}
            </div>
          );
        })}
        {adding
          .filter((path) => !folders.some((f) => f.path === path))
          .map((path) => (
            <PendingRow
              key={`adding:${path}`}
              path={path}
              label={importing.includes(path) ? t.pack.importing : t.folders.adding}
            />
          ))}
      </section>

      {duplicates !== null && (
        <section className="panel settings-section" aria-label={t.folders.duplicatesTitle}>
          <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 8 }}>
            <h2 style={{ margin: 0, fontSize: 15 }}>{t.folders.duplicatesTitle}</h2>
            <button className="btn small" onClick={() => setDuplicates(null)}>
              {t.folders.duplicatesHide}
            </button>
          </div>
          {duplicates.length === 0 ? (
            <p className="muted" style={{ marginTop: 8 }}>{t.folders.duplicatesNone}</p>
          ) : (
            <>
              <p className="settings-help" style={{ paddingTop: 6 }}>
                {t.folders.duplicatesSummary(
                  duplicates.length,
                  formatSize(duplicates.reduce((sum, g) => sum + g.wastedBytes, 0)),
                )}
              </p>
              <div className="dup-list">
                {duplicates.slice(0, 50).map((group) => (
                  <div key={group.contentHash} className="dup-group">
                    <div className="dup-head">
                      <strong>{t.folders.duplicatesCopies(group.paths.length)}</strong>
                      <span className="muted">
                        {formatSize(group.size)} · +{formatSize(group.wastedBytes)}
                      </span>
                    </div>
                    <ul className="dup-paths">
                      {group.paths.map((p) => (
                        <li key={p}>
                          <code title={p}><bdi>{p}</bdi></code>
                          <button
                            className="btn small"
                            onClick={() => void backend.revealPath(p).catch(fail)}
                          >
                            {t.folders.duplicatesReveal}
                          </button>
                        </li>
                      ))}
                    </ul>
                  </div>
                ))}
              </div>
            </>
          )}
        </section>
      )}
    </div>
  );
}

/** A row whose folder is being added or removed: shown at once, no actions. */
function PendingRow({ path, label }: { path: string; label: string }) {
  return (
    <div className="table-row pending" aria-busy="true">
      <div className="folder-grid">
        <div className="cell-folder">
          <FolderIcon size={16} />
          <div>
            <div className="folder-path" title={path}>
              <bdi>{path}</bdi>
            </div>
          </div>
        </div>
        <div className="num muted">–</div>
        <div className="cell-status">
          <span className="tag">
            <span className="spinner" aria-hidden="true" /> {label}
          </span>
        </div>
        <div className="muted">–</div>
        <div />
      </div>
    </div>
  );
}
