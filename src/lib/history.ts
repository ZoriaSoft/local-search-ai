// Search history: the last searches and the ones the user saved, kept in
// this computer's WebView storage (never sent anywhere).

export interface SearchHistory {
  /** Newest first. */
  recent: string[];
  /** In the order the user saved them. */
  saved: string[];
}

export const RECENT_LIMIT = 15;
export const SAVED_LIMIT = 30;
const STORAGE_KEY = "arsiv.searchHistory";

export const EMPTY_HISTORY: SearchHistory = { recent: [], saved: [] };

/** Two searches are the same when they differ only in spacing or case. */
export function sameQuery(a: string, b: string): boolean {
  const norm = (s: string) => s.trim().replace(/\s+/g, " ").toLocaleLowerCase("tr-TR");
  return norm(a) === norm(b);
}

function clean(query: string): string {
  return query.trim().replace(/\s+/g, " ");
}

/** `query` at the top of the recent list (moved there if it was already in it). */
export function remember(history: SearchHistory, query: string): SearchHistory {
  const text = clean(query);
  if (!text) return history;
  if (history.recent[0] !== undefined && history.recent[0] === text) return history;
  const recent = [text, ...history.recent.filter((q) => !sameQuery(q, text))].slice(0, RECENT_LIMIT);
  return { ...history, recent };
}

export function isSaved(history: SearchHistory, query: string): boolean {
  return history.saved.some((q) => sameQuery(q, query));
}

/** Saves `query`, or takes it off the saved list when it is already there. */
export function toggleSaved(history: SearchHistory, query: string): SearchHistory {
  const text = clean(query);
  if (!text) return history;
  if (isSaved(history, text)) return { ...history, saved: history.saved.filter((q) => !sameQuery(q, text)) };
  return { ...history, saved: [...history.saved, text].slice(-SAVED_LIMIT) };
}

export function forgetRecent(history: SearchHistory, query: string): SearchHistory {
  return { ...history, recent: history.recent.filter((q) => !sameQuery(q, query)) };
}

export function clearRecent(history: SearchHistory): SearchHistory {
  return { ...history, recent: [] };
}

/** Reads stored history; anything unreadable counts as empty. */
export function parseHistory(raw: string | null): SearchHistory {
  if (!raw) return EMPTY_HISTORY;
  try {
    const value: unknown = JSON.parse(raw);
    if (!value || typeof value !== "object") return EMPTY_HISTORY;
    const list = (key: string, limit: number) => {
      const items = (value as Record<string, unknown>)[key];
      return Array.isArray(items)
        ? items.filter((q): q is string => typeof q === "string" && q.trim() !== "").map(clean).slice(0, limit)
        : [];
    };
    return { recent: list("recent", RECENT_LIMIT), saved: list("saved", SAVED_LIMIT) };
  } catch {
    return EMPTY_HISTORY;
  }
}

export function loadHistory(): SearchHistory {
  try {
    return parseHistory(localStorage.getItem(STORAGE_KEY));
  } catch {
    return EMPTY_HISTORY;
  }
}

export function storeHistory(history: SearchHistory): void {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(history));
  } catch {
    // Storage full or blocked: history is a convenience, never an error.
  }
}
