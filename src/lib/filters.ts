import type { FileKind } from "../api/types";

export interface SearchFilterState<D extends string = string, S extends string = string> {
  kinds: FileKind[];
  range: D;
  size: S;
  folderId?: number | null;
}

export function hasActiveFilters(state: SearchFilterState): boolean {
  return state.kinds.length > 0 || state.range !== "all" || state.size !== "all" || (state.folderId ?? null) !== null;
}

export function clearedFilters(): Required<SearchFilterState<"all", "all">> {
  return { kinds: [], range: "all", size: "all", folderId: null };
}
