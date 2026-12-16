import assert from "node:assert/strict";
import { test } from "node:test";

import {
  EMPTY_HISTORY,
  RECENT_LIMIT,
  clearRecent,
  forgetRecent,
  isSaved,
  parseHistory,
  remember,
  sameQuery,
  toggleSaved,
} from "./history.ts";

test("remember puts the newest first without duplicates", () => {
  let h = remember(EMPTY_HISTORY, "kira sözleşmesi");
  h = remember(h, "fatura");
  h = remember(h, "  KİRA   sözleşmesi ");
  assert.deepEqual(h.recent, ["KİRA sözleşmesi", "fatura"]);
});

test("remember ignores empty text and keeps the list short", () => {
  assert.equal(remember(EMPTY_HISTORY, "   "), EMPTY_HISTORY);
  let h = EMPTY_HISTORY;
  for (let i = 0; i < RECENT_LIMIT + 5; i++) h = remember(h, `arama ${i}`);
  assert.equal(h.recent.length, RECENT_LIMIT);
  assert.equal(h.recent[0], `arama ${RECENT_LIMIT + 4}`);
});

test("Turkish case: İ and i are the same letter, I and ı too", () => {
  assert.ok(sameQuery("İzmir", "izmir"));
  assert.ok(sameQuery("IRMAK", "ırmak"));
  assert.ok(!sameQuery("IRMAK", "irmak"));
});

test("toggleSaved saves and unsaves", () => {
  let h = toggleSaved(EMPTY_HISTORY, "ihale şartnamesi");
  assert.ok(isSaved(h, "İHALE şartnamesi"));
  h = toggleSaved(h, "ihale  şartnamesi");
  assert.deepEqual(h.saved, []);
});

test("forget and clear touch only the recent list", () => {
  let h = toggleSaved(remember(remember(EMPTY_HISTORY, "a"), "b"), "a");
  h = forgetRecent(h, "a");
  assert.deepEqual(h.recent, ["b"]);
  h = clearRecent(h);
  assert.deepEqual(h, { recent: [], saved: ["a"] });
});

test("parseHistory survives anything stored", () => {
  assert.deepEqual(parseHistory(null), EMPTY_HISTORY);
  assert.deepEqual(parseHistory("{bozuk"), EMPTY_HISTORY);
  assert.deepEqual(parseHistory("[1,2]"), EMPTY_HISTORY);
  assert.deepEqual(parseHistory('{"recent":["x", 3, "", " y  z "],"saved":"no"}'), { recent: ["x", "y z"], saved: [] });
});
