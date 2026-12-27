import { useEffect, useRef, useState, type RefObject } from "react";

import type { Backend } from "../api/client";
import { toApiError } from "../api/client";
import type { ApiError, ExportFormat, FileKind, FolderInfo, LlmAnswer, SearchHit, SearchSort } from "../api/types";
import { FILE_KINDS, SEARCH_SORTS } from "../api/types";
import { language, t } from "../i18n";
import { formatCount, formatDate } from "../lib/format";
import { clearedFilters, hasActiveFilters } from "../lib/filters";
import { nameRanges } from "../lib/nameRanges";
import type { IndexRevision } from "../lib/indexRevision";
import { Highlighted } from "./Highlighted";
import { KindTile } from "./KindTile";
import { DownloadIcon, SearchIcon, WarnIcon } from "./Icons";
import { Preview } from "./Preview";

export type DateRange = keyof typeof t.filters.dateOptions;
export type SizeRange = keyof typeof t.filters.sizeOptions;

interface Props {
  backend: Backend;
  query: string;
  indexRevision: IndexRevision;
  kinds: FileKind[];
  onKinds: (kinds: FileKind[]) => void;
  range: DateRange;
  onRange: (range: DateRange) => void;
  size: SizeRange;
  onSize: (size: SizeRange) => void;
  folders: FolderInfo[];
  folderId: number | null;
  onFolderId: (id: number | null) => void;
  onRefineQuery: (extraTerm: string) => void;
  onApplyQuery: (nextQuery: string) => void;
  llmReady: boolean;
  sort: SearchSort;
  onSort: (sort: SearchSort) => void;
  onExport: (format: ExportFormat) => void;
  exporting: boolean;
  onHelp: () => void;
  hits: SearchHit[];
  total: number;
  tookMs: number;
  loading: boolean;
  error: ApiError | null;
  selected: string | null;
  onSelect: (path: string) => void;
  onOpen: (path: string, reveal?: boolean) => void;
  onRetry: () => void;
  onMore: () => void;
  documentCount: number;
  listRef: RefObject<HTMLUListElement | null>;
  onError: (message: string) => void;
}

/** "Dışa aktar" with its two formats. */
function ExportMenu({ onExport, busy }: { onExport: (format: ExportFormat) => void; busy: boolean }) {
  const [open, setOpen] = useState(false);
  const wrap = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const outside = (event: MouseEvent) => {
      if (!wrap.current?.contains(event.target as Node)) setOpen(false);
    };
    const escape = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpen(false);
    };
    document.addEventListener("mousedown", outside);
    document.addEventListener("keydown", escape);
    return () => {
      document.removeEventListener("mousedown", outside);
      document.removeEventListener("keydown", escape);
    };
  }, [open]);
  const pick = (format: ExportFormat) => {
    setOpen(false);
    onExport(format);
  };
  return (
    <div className="menu-wrap" ref={wrap}>
      <button
        className="btn small"
        aria-haspopup="menu"
        aria-expanded={open}
        disabled={busy}
        title={t.exporting.title}
        onClick={() => setOpen((value) => !value)}
      >
        {busy ? <span className="spinner" aria-hidden="true" /> : <DownloadIcon size={14} />}
        {busy ? t.exporting.working : t.exporting.button}
      </button>
      {open && (
        <div className="menu" role="menu">
          <button role="menuitem" onClick={() => pick("xlsx")}>
            {t.exporting.xlsx}
          </button>
          <button role="menuitem" onClick={() => pick("csv")}>
            {t.exporting.csv}
          </button>
          <p className="menu-note">{t.exporting.note}</p>
        </div>
      )}
    </div>
  );
}

export function SearchView(props: Props) {
  const { backend, query, kinds, onKinds, range, onRange, size, onSize, folders, folderId, onFolderId, llmReady, hits, total, tookMs, loading, error, selected } = props;
  const [refineText, setRefineText] = useState("");
  // Optional M4B local LLM controls (only rendered when llmReady is true).
  const [naturalOpen, setNaturalOpen] = useState(false);
  const [naturalText, setNaturalText] = useState("");
  const [naturalResult, setNaturalResult] = useState<string | null>(null);
  const [naturalBusy, setNaturalBusy] = useState(false);
  const [aiSelected, setAiSelected] = useState<string[]>([]);
  const [multiQuestion, setMultiQuestion] = useState("");
  const [multiBusy, setMultiBusy] = useState(false);
  const [multiAnswer, setMultiAnswer] = useState<LlmAnswer | null>(null);
  const filtersActive = hasActiveFilters({ kinds, range, size, folderId });
  const hasMore = total > hits.length;

  const toggleAiSelect = (path: string) => {
    setAiSelected((current) => {
      if (current.includes(path)) return current.filter((p) => p !== path);
      if (current.length >= 5) return current;
      return [...current, path];
    });
  };

  let body: React.ReactNode;
  if (error) {
    body = (
      <div className="notice bad block" role="alert">
        <WarnIcon size={15} />
        <span>{t.errors[error.code]}</span>
        <button className="btn small" onClick={props.onRetry}>
          {t.retry}
        </button>
      </div>
    );
  } else if (!query.trim()) {
    body = (
      <div className="state">
        <div>
          <span className="state-icon" aria-hidden="true">
            <SearchIcon size={26} />
          </span>
          <h2>{t.empty.readyTitle}</h2>
          <p>{t.empty.readyBody(props.documentCount)}</p>
          <ul className="tips">
            {t.empty.tips.map((tip) => (
              <li key={tip}>{tip}</li>
            ))}
          </ul>
          <button className="btn small help-open" onClick={props.onHelp}>
            {t.help.open}
          </button>
        </div>
      </div>
    );
  } else if (loading && hits.length === 0) {
    body = (
      <div aria-busy="true">
        {[0, 1, 2, 3, 4].map((i) => (
          <div className="skeleton" key={i}>
            <i />
            <i />
            <i />
          </div>
        ))}
      </div>
    );
  } else if (hits.length === 0) {
    body = (
      <div className="state">
        <div>
          <h2>{t.empty.noResultsTitle}</h2>
          <p>{t.empty.noResultsBody}</p>
          {filtersActive && (
            <button
              className="btn"
              onClick={() => {
                const reset = clearedFilters();
                onKinds(reset.kinds);
                onRange(reset.range);
                onSize(reset.size);
                onFolderId(reset.folderId);
              }}
            >
              {t.empty.clearFilters}
            </button>
          )}
        </div>
      </div>
    );
  } else {
    body = (
      <>
        <ul className="results" role="listbox" aria-label={t.search.resultsLabel} ref={props.listRef} tabIndex={0}>
          {hits.map((hit) => (
            <li
              key={hit.path}
              data-path={hit.path}
              role="option"
              aria-selected={hit.path === selected}
              className="hit"
              onClick={() => props.onSelect(hit.path)}
              onDoubleClick={() => props.onOpen(hit.path)}
            >
              {llmReady && (
                <input
                  type="checkbox"
                  className="hit-check"
                  title={t.ai.selectForAi}
                  aria-label={t.ai.selectForAi}
                  checked={aiSelected.includes(hit.path)}
                  onClick={(e) => e.stopPropagation()}
                  onChange={() => toggleAiSelect(hit.path)}
                />
              )}
              <KindTile kind={hit.kind} />
              <div className="hit-main">
                <div className="hit-name" title={hit.fileName}>
                  <Highlighted text={hit.fileName} ranges={nameRanges(hit.fileName, query)} />
                </div>
                <div className="hit-path" title={hit.folder}>
                  <bdi>{hit.folder}</bdi>
                </div>
                {hit.snippets.map((snippet, i) => (
                  <p className="snippet" key={i}>
                    {snippet.page !== null && hit.pageCount > 1 && <span className="pg">{t.search.pageOf(snippet.page)}</span>}
                    <Highlighted text={snippet.text} ranges={snippet.highlights} />
                  </p>
                ))}
                <div className="tags">
                  {(hit.hitCount ?? 0) > 0 && (
                    <span className="tag">{t.search.hitSummary(hit.hitCount ?? 0, hit.matchedPages ?? 1)}</span>
                  )}
                  {hit.nameOnly && (
                    <span className="tag info" title={t.search.nameOnlyHelp}>
                      {t.search.nameOnly}
                    </span>
                  )}
                  {hit.semanticOnly && <span className="tag info">{t.search.semanticOnly}</span>}
                  {hit.ocrPages > 0 && <span className="tag">{t.search.ocrPages(hit.ocrPages, hit.pageCount)}</span>}
                  {hit.failedPages > 0 && (
                    <span className="tag bad">
                      <WarnIcon size={12} /> {t.search.failedPages(hit.failedPages)}
                    </span>
                  )}
                  {hit.lowConfidencePages > 0 && (
                    <span className="tag warn">
                      <WarnIcon size={12} /> {t.search.lowConfidence(hit.lowConfidencePages)}
                    </span>
                  )}
                </div>
              </div>
              <div className="hit-side">
                <span>{formatDate(hit.modified)}</span>
                <span>{t.search.pages(hit.pageCount)}</span>
              </div>
            </li>
          ))}
        </ul>
        {hasMore && (
          <div className="more">
            <button className="btn" onClick={props.onMore} disabled={loading}>
              {t.search.loadMore}
            </button>
          </div>
        )}
      </>
    );
  }

  return (
    <div className="search-view">
      <div className="toolbar" role="toolbar" aria-label={t.filters.kinds}>
        <div className="segmented" role="group" aria-label={t.filters.kinds}>
          <button aria-pressed={kinds.length === 0} onClick={() => onKinds([])}>
            {t.filters.allKinds}
          </button>
          {FILE_KINDS.map((kind) => (
            <button
              key={kind}
              aria-pressed={kinds.includes(kind)}
              onClick={() => onKinds(kinds.includes(kind) ? kinds.filter((x) => x !== kind) : [...kinds, kind])}
            >
              {t.kind[kind]}
            </button>
          ))}
        </div>
        <label className="select">
          <span>{t.filters.date}</span>
          <select value={range} onChange={(e) => onRange(e.target.value as DateRange)}>
            {(Object.keys(t.filters.dateOptions) as DateRange[]).map((key) => (
              <option key={key} value={key}>
                {t.filters.dateOptions[key]}
              </option>
            ))}
          </select>
        </label>
        <label className="select">
          <span>{t.filters.size}</span>
          <select value={size} onChange={(e) => onSize(e.target.value as SizeRange)}>
            {(Object.keys(t.filters.sizeOptions) as SizeRange[]).map((key) => (
              <option key={key} value={key}>
                {t.filters.sizeOptions[key]}
              </option>
            ))}
          </select>
        </label>
        {folders.length > 1 && (
          <label className="select">
            <span>{t.filters.folder}</span>
            <select
              value={folderId === null ? "" : String(folderId)}
              onChange={(e) => onFolderId(e.target.value ? Number(e.target.value) : null)}
            >
              <option value="">{t.filters.allFolders}</option>
              {folders.map((f) => (
                <option key={f.id} value={String(f.id)}>
                  {f.path.split(/[\\/]/).filter(Boolean).pop() ?? f.path}
                </option>
              ))}
            </select>
          </label>
        )}
        <label className="select">
          <span>{t.filters.sort}</span>
          <select value={props.sort} onChange={(e) => props.onSort(e.target.value as SearchSort)}>
            {SEARCH_SORTS.map((key) => (
              <option key={key} value={key}>
                {t.filters.sortOptions[key]}
              </option>
            ))}
          </select>
        </label>
        {query.trim() && !error && (
          <span className="result-meta">
            <strong>{formatCount(total)}</strong> {t.search.resultWord}
            {t.search.showing(hits.length, total)} · {t.search.took(tookMs)}
          </span>
        )}
        {query.trim() && !error && total > 0 && (
          <form
            className="refine-form"
            onSubmit={(e) => {
              e.preventDefault();
              const term = refineText.trim();
              if (!term) return;
              props.onRefineQuery(term);
              setRefineText("");
            }}
          >
            <input
              type="search"
              className="refine-input"
              value={refineText}
              onChange={(e) => setRefineText(e.target.value)}
              placeholder={t.search.refinePlaceholder}
              aria-label={t.search.refinePlaceholder}
            />
            <button type="submit" className="btn small" disabled={!refineText.trim()}>
              {t.search.refineButton}
            </button>
          </form>
        )}
        {llmReady && (
          <button
            type="button"
            className="btn small"
            aria-pressed={naturalOpen}
            onClick={() => setNaturalOpen((v) => !v)}
          >
            {t.ai.naturalToggle}
          </button>
        )}
        {query.trim() && !error && total > 0 && <ExportMenu onExport={props.onExport} busy={props.exporting} />}
      </div>
      {llmReady && naturalOpen && (
        <div className="ai-bar">
          <form
            style={{ display: "flex", gap: 8, flex: "1 1 320px", flexWrap: "wrap", alignItems: "center" }}
            onSubmit={(e) => {
              e.preventDefault();
              const prompt = naturalText.trim();
              if (!prompt || naturalBusy) return;
              setNaturalBusy(true);
              setNaturalResult(null);
              void backend
                .translateNaturalQuery(prompt)
                .then((res) => setNaturalResult(res.query))
                .catch((err: unknown) => props.onError(toApiError(err).message || t.errors[toApiError(err).code]))
                .finally(() => setNaturalBusy(false));
            }}
          >
            <input
              type="text"
              className="ai-input"
              value={naturalText}
              onChange={(e) => setNaturalText(e.target.value)}
              placeholder={t.ai.naturalPlaceholder}
              disabled={naturalBusy}
            />
            <button type="submit" className="btn small primary" disabled={naturalBusy || !naturalText.trim()}>
              {naturalBusy ? t.ai.naturalConverting : t.ai.naturalConvert}
            </button>
          </form>
          {naturalResult && (
            <div style={{ display: "flex", gap: 8, alignItems: "center", flexWrap: "wrap" }}>
              <code>{naturalResult}</code>
              <button
                type="button"
                className="btn small primary"
                onClick={() => {
                  props.onApplyQuery(naturalResult);
                  setNaturalResult(null);
                  setNaturalOpen(false);
                }}
              >
                {t.ai.naturalApply}
              </button>
            </div>
          )}
        </div>
      )}
      {llmReady && aiSelected.length > 0 && (
        <div className="ai-bar">
          <strong style={{ fontSize: 12.5 }}>{t.ai.askSelected(aiSelected.length)}</strong>
          <form
            style={{ display: "flex", gap: 8, flex: "1 1 280px", flexWrap: "wrap", alignItems: "center" }}
            onSubmit={(e) => {
              e.preventDefault();
              const q = multiQuestion.trim();
              if (!q || multiBusy) return;
              setMultiBusy(true);
              void backend
                .askDocuments(aiSelected, q, language)
                .then((ans) => setMultiAnswer(ans))
                .catch((err: unknown) => props.onError(toApiError(err).message || t.errors[toApiError(err).code]))
                .finally(() => setMultiBusy(false));
            }}
          >
            <input
              type="text"
              className="ai-input"
              value={multiQuestion}
              onChange={(e) => setMultiQuestion(e.target.value)}
              placeholder={t.ai.askSelectedPlaceholder}
              disabled={multiBusy}
            />
            <button type="submit" className="btn small primary" disabled={multiBusy || !multiQuestion.trim()}>
              {multiBusy ? t.ai.asking : t.ai.askButton}
            </button>
            <button
              type="button"
              className="btn small"
              onClick={() => {
                setAiSelected([]);
                setMultiAnswer(null);
              }}
            >
              {t.ai.clearSelected}
            </button>
          </form>
        </div>
      )}
      {multiAnswer && (
        <div className="ai-drawer" role="region" aria-live="polite">
          <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 8 }}>
            <span className="muted">{t.ai.meta(multiAnswer.model, multiAnswer.tookMs)}</span>
            <button className="btn small" onClick={() => setMultiAnswer(null)}>
              {t.close}
            </button>
          </div>
          <p className="ai-answer">{multiAnswer.text}</p>
          {multiAnswer.citations.length > 0 && (
            <div className="ai-citations">
              {multiAnswer.citations.map((c, idx) => (
                <button
                  key={`${c.path}-${c.page}-${idx}`}
                  type="button"
                  className="tag info link"
                  onClick={() => props.onSelect(c.path)}
                >
                  {c.fileName} · {t.search.pageOf(c.page)}
                </button>
              ))}
            </div>
          )}
        </div>
      )}
      <div className="split">
        <section className="results-pane" aria-label={t.search.resultsLabel}>
          {body}
        </section>
        <Preview
          backend={backend}
          path={selected && hits.some((h) => h.path === selected) ? selected : null}
          query={query}
          indexRevision={props.indexRevision}
          llmReady={llmReady}
          onError={props.onError}
        />
      </div>
    </div>
  );
}
