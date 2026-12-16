import { useRef, useState, type RefObject } from "react";

import type { IndexProgress } from "../api/types";
import { t } from "../i18n";
import { isSaved, type SearchHistory } from "../lib/history";
import { CheckIcon, ClockIcon, CloseIcon, SearchIcon, StarIcon } from "./Icons";

interface Props {
  inputRef: RefObject<HTMLInputElement | null>;
  query: string;
  onQuery: (text: string) => void;
  progress: IndexProgress;
  disabled: boolean; // first run: nothing to search yet
  onActivity: () => void;
  onHelp: () => void;
  history: SearchHistory;
  onToggleSaved: (query: string) => void;
  onForget: (query: string) => void;
  onClearRecent: () => void;
}

/** Product bar: brand, the one search box, and what the indexer is doing. */
export function TopBar(props: Props) {
  const { inputRef, query, onQuery, progress, disabled, onActivity, onHelp, history } = props;
  const [panel, setPanel] = useState(false);
  const box = useRef<HTMLDivElement>(null);
  const showPanel = panel && !query && !disabled;
  const saved = query.trim() !== "" && isSaved(history, query);
  // Buttons in the panel keep the focus in the search box, so the panel
  // does not close between mouse down and click.
  const keepFocus = (event: React.MouseEvent) => event.preventDefault();
  const item = (text: string, starred: boolean) => (
    <li key={(starred ? "s:" : "r:") + text}>
      <button className="history-item" onMouseDown={keepFocus} onClick={() => onQuery(text)} title={text}>
        {starred ? <StarIcon size={13} filled /> : <ClockIcon size={13} />}
        <span>{text}</span>
      </button>
      <button
        className="icon-btn"
        onMouseDown={keepFocus}
        onClick={() => (starred ? props.onToggleSaved(text) : props.onForget(text))}
        aria-label={starred ? t.history.unsave : t.history.forget}
        title={starred ? t.history.unsave : t.history.forget}
      >
        <CloseIcon size={12} />
      </button>
    </li>
  );
  const busy = progress.phase !== "idle";
  const done = Math.max(progress.textDone ?? 0, progress.done);
  const label = !busy
    ? t.activity.idle
    : progress.phase === "embedding"
      ? t.activity.embedding
      : t.activity.busy(done, progress.total);

  return (
    <header className="topbar">
      <div className="brand">
        <span className="brand-mark" aria-hidden="true">
          <svg viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round">
            <rect x="3.5" y="4" width="17" height="5" rx="1" />
            <path d="M5.5 9v9.5a1 1 0 0 0 1 1h11a1 1 0 0 0 1-1V9M10 13h4" />
          </svg>
        </span>
        <span className="brand-text">
          <strong>{t.appName}</strong>
          <small>{t.appTagline}</small>
        </span>
      </div>
      <div
        className="searchbox"
        ref={box}
        onFocus={() => setPanel(true)}
        onBlur={(event) => {
          if (!box.current?.contains(event.relatedTarget as Node | null)) setPanel(false);
        }}
      >
        <SearchIcon className="lead" size={18} />
        <input
          ref={inputRef}
          type="search"
          value={query}
          onChange={(e) => onQuery(e.target.value)}
          placeholder={t.search.placeholder}
          aria-label={t.search.label}
          spellCheck={false}
          autoComplete="off"
          disabled={disabled}
        />
        {query ? (
          <>
            <button
              className={`icon-btn save${saved ? " on" : ""}`}
              onClick={() => props.onToggleSaved(query)}
              aria-pressed={saved}
              aria-label={saved ? t.history.unsave : t.history.save}
              title={saved ? t.history.unsave : t.history.save}
            >
              <StarIcon filled={saved} />
            </button>
            <button className="icon-btn clear" onClick={() => onQuery("")} aria-label={t.search.clear} title={t.search.clear}>
              <CloseIcon />
            </button>
          </>
        ) : (
          <kbd className="hint" aria-hidden="true">
            {t.search.shortcut}
          </kbd>
        )}
        {showPanel && (
          <div className="history-panel" aria-label={t.history.open}>
            {history.saved.length > 0 && (
              <section>
                <h3>{t.history.saved}</h3>
                <ul>{history.saved.map((q) => item(q, true))}</ul>
              </section>
            )}
            {history.recent.length > 0 && (
              <section>
                <h3>{t.history.recent}</h3>
                <ul>{history.recent.map((q) => item(q, false))}</ul>
                <div className="history-foot">
                  <button className="btn small" onMouseDown={keepFocus} onClick={props.onClearRecent}>
                    {t.history.clear}
                  </button>
                </div>
              </section>
            )}
            {history.saved.length === 0 && history.recent.length === 0 && <p className="history-empty">{t.history.empty}</p>}
          </div>
        )}
      </div>
      <button className="help-btn" onClick={onHelp} disabled={disabled} title={t.help.title}>
        <span aria-hidden="true">?</span> {t.help.button}
      </button>
      <button
        className={`activity${busy ? " busy" : ""}`}
        onClick={onActivity}
        title={t.activity.open}
        disabled={disabled}
      >
        {busy ? <span className="spinner" aria-hidden="true" /> : <CheckIcon size={15} />}
        <span>{progress.cancelling ? t.index.cancelling : label}</span>
      </button>
    </header>
  );
}
