import { useEffect, useRef, useState } from "react";

import type { Backend } from "../api/client";
import { toApiError } from "../api/client";
import type { FileKind, PackInfo } from "../api/types";
import { DEFAULT_KINDS } from "../api/types";
import { t } from "../i18n";
import { formatCount, formatDate, formatDateTime } from "../lib/format";
import { KindPicker } from "./KindPicker";

interface Props {
  backend: Backend;
  paths: string[];
  /** `packs`: folder path → index pack file to start from (only folders that use one). */
  onConfirm: (kinds: FileKind[], packs: Record<string, string>) => void;
  onCancel: () => void;
}

/**
 * Shown after folders are picked: which file kinds to index (all but .log by
 * default) and, when a ready index exists for the folder (saved inside it, or
 * chosen by the user), whether to start from it instead of reading every file.
 */
export function AddFolderDialog({ backend, paths, onConfirm, onCancel }: Props) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [kinds, setKinds] = useState<FileKind[]>(DEFAULT_KINDS);
  const [packs, setPacks] = useState<Record<string, PackInfo>>({});
  const [chosen, setChosen] = useState(false);
  const [usePacks, setUsePacks] = useState(true);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    const element = dialog.current;
    if (element && !element.open) element.showModal();
    return () => element?.close();
  }, []);

  // A pack saved inside a picked folder is found without asking.
  useEffect(() => {
    let alive = true;
    for (const path of paths) {
      backend
        .findFolderPack(path)
        .then((pack) => {
          if (alive && pack) setPacks((current) => (path in current ? current : { ...current, [path]: pack }));
        })
        .catch(() => {});
    }
    return () => {
      alive = false;
    };
  }, [backend, paths]);

  const single = paths.length === 1 ? paths[0] : undefined;
  const found = paths.filter((path) => packs[path]);

  const choose = async () => {
    if (single === undefined) return;
    setError(null);
    try {
      const pack = await backend.pickPack();
      if (pack) {
        setPacks((current) => ({ ...current, [single]: pack }));
        setChosen(true);
        setUsePacks(true);
      }
    } catch (e) {
      setError(t.errors[toApiError(e).code]);
    }
  };

  const confirm = () => {
    if (kinds.length === 0) return;
    const selected: Record<string, string> = {};
    if (usePacks) for (const path of found) selected[path] = packs[path]!.path;
    onConfirm(kinds, selected);
  };

  return (
    <dialog
      ref={dialog}
      className="dialog"
      aria-labelledby="add-folder-title"
      onCancel={(event) => {
        event.preventDefault();
        onCancel();
      }}
    >
      <form
        method="dialog"
        onSubmit={(event) => {
          event.preventDefault();
          confirm();
        }}
      >
        <h2 id="add-folder-title">{paths.length > 1 ? t.kinds.addTitleMany(paths.length) : t.kinds.addTitle}</h2>
        <ul className="dialog-paths">
          {paths.map((path) => (
            <li key={path} className="dialog-path" title={path}>
              <bdi>{path}</bdi>
            </li>
          ))}
        </ul>
        {found.length > 0 ? (
          <div className="pack-choice">
            <label>
              <input type="checkbox" checked={usePacks} onChange={(e) => setUsePacks(e.target.checked)} />
              <span>
                <strong>{t.pack.use}</strong>
                <span className="pack-note">{chosen ? t.pack.chosen : t.pack.found}</span>
              </span>
            </label>
            <ul>
              {found.map((path) => {
                const pack = packs[path]!;
                return (
                  <li key={path}>
                    <span>{t.pack.detail(pack.computer, formatDateTime(pack.createdAt), formatCount(pack.fileCount))}</span>
                    {pack.oldestModified != null && pack.newestModified != null && (
                      <span className="pack-note">
                        {t.pack.dates(
                          formatDate(pack.oldestModified),
                          formatDate(pack.newestModified),
                          pack.lastScanAt != null ? formatDateTime(pack.lastScanAt) : null,
                        )}
                      </span>
                    )}
                    <span className="pack-note" title={pack.sourceFolder}>
                      <bdi>{t.pack.source(pack.sourceFolder)}</bdi>
                    </span>
                  </li>
                );
              })}
            </ul>
            {usePacks && <p className="pack-note">{t.pack.useHelp}</p>}
          </div>
        ) : (
          single !== undefined && (
            <button type="button" className="btn small pack-pick" onClick={() => void choose()}>
              {t.pack.choose}
            </button>
          )
        )}
        {error && (
          <p className="kind-error" role="alert">
            {error}
          </p>
        )}
        <KindPicker value={kinds} onChange={setKinds} />
        <p className="dialog-help">{t.kinds.help}</p>
        <div className="dialog-actions">
          <button type="button" className="btn" onClick={onCancel}>
            {t.kinds.cancel}
          </button>
          <button type="submit" className="btn primary" disabled={kinds.length === 0}>
            {paths.length > 1 ? t.kinds.addMany(paths.length) : t.kinds.add}
          </button>
        </div>
      </form>
    </dialog>
  );
}
