import assert from "node:assert/strict";
import test from "node:test";

import { clearedFilters, hasActiveFilters } from "./filters.ts";

test("hasActiveFilters detects kind, date, size and folder filters", () => {
  assert.equal(hasActiveFilters({ kinds: [], range: "all", size: "all", folderId: null }), false);
  assert.equal(hasActiveFilters({ kinds: ["pdf"], range: "all", size: "all" }), true);
  assert.equal(hasActiveFilters({ kinds: [], range: "week", size: "all" }), true);
  assert.equal(hasActiveFilters({ kinds: [], range: "all", size: "large" }), true);
  assert.equal(hasActiveFilters({ kinds: [], range: "all", size: "all", folderId: 3 }), true);
});

test("clearedFilters resets kinds, date range, size range and folderId together", () => {
  const reset = clearedFilters();
  assert.deepEqual(reset, { kinds: [], range: "all", size: "all", folderId: null });
  assert.equal(hasActiveFilters(reset), false);
});
