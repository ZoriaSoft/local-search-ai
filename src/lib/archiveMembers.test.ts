import assert from "node:assert/strict";
import { test } from "node:test";

import { memberStarts } from "./archiveMembers.ts";

test("pages that start a file inside an archive", () => {
  const pages = [
    { index: 0, text: "2023/not.txt\nrapor.pdf\nbozuk.docx\nklasör/", error: null },
    { index: 1, text: "not.txt\n\neski liste", error: null },
    { index: 2, text: "rapor.pdf\n\nbirinci sayfa", error: null },
    { index: 3, text: "ikinci sayfa", error: null },
    { index: 4, text: "", error: "bozuk.docx: Not a valid Word document" },
  ];
  assert.deepEqual([...memberStarts(pages)], [1, 2, 4]);
  assert.deepEqual([...memberStarts([])], []);
});
