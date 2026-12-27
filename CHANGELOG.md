# Changelog

## 0.9.0 — 2026-12-27

- Intranet shared delta-index sync: a folder can act as Standalone, Primary
  Indexer (Publisher — publishes lock-free base/delta `.zarsiv` packs under
  `.zoria-index/` with automatic compaction) or Read-Only Follower (Subscriber
  — pulls deltas automatically without walking or OCRing the network share),
  with optional per-hit Windows read-access filtering.
- Intranet offline updates (`latest.json` + SHA-256 verification from a local
  or shared folder) and Portable ZIP packaging (`portable.flag` keeps catalog
  and index data next to the executable).
- Performance and scale: `.zarsiv` format v2 carries document metadata
  (author/title) and compact OCR word boxes for instant page highlights;
  in-memory semantic vectors use contiguous 512d scalar-quantized int8 (~6x
  less RAM) with parallel scans; Tantivy schema v5 promotes `page` to a fast
  field.
- Advanced search: parenthesized Boolean AST (`(A OR B) AND C NOT D`), safe
  `/regex/` search with highlighting, per-hit match and page counts, Text
  preview Previous/Next Match navigation (`F3`/`Shift+F3`) and "Matched pages
  only", single-folder filter, "Search within results", Duplicate Files report,
  editable custom synonym dictionary (plus shared `.zoria-index/sozluk.txt`),
  and embedded image OCR for `.docx` and `.pptx`.
- Optional offline local AI layer (zero RAM and hidden controls when
  unconfigured): ONNX cross-encoder reranker (`ort` + `tokenizers`) and
  loopback-only (`127.0.0.1`) 1.5B–2B GGUF `llama-server` assistant for
  document summaries, citation-grounded multi-document QA, and natural-language
  to operator query translation.
- Refreshed Warm Paper & Ink light and dark UI theme (zero blur, lightweight
  for standard office PCs).

## 0.6.0 — 2026-12-16

- Sort results by date, name, size or folder as well as by relevance; the
  order covers the whole result set. "Export" saves all results of a search
  to Excel (.xlsx) or CSV. The last 15 searches and up to 30 saved ones are
  kept on this computer and offered under the search box.
- Field search: name:, folder:, type:, author:, title:/subject:, from:, to:
  (Turkish names work too). date: finds dates written inside documents
  (12.03.2024, 12 Mart 2024, a month, a year or a range), modified: the
  file date. Author and title come from PDF and Office properties, sender
  and recipients from e-mails and e-Yazışma packages.
- ZIP, 7z and RAR archives are read: every name inside is searchable, and
  each member the app can read is read with its own reader, within size
  limits. "Open this file" in the preview opens a member from a read-only
  copy. RAR uses the tar.exe that ships with Windows 10 1803 and later.
  Outlook data files (.pst) are read item by item with their folders,
  headers and attachments; .ost files are not.
- Scanned pages: the words a search matched are marked on the page image,
  with buttons to step to the previous and next match across pages.
- Share a folder's index: "Share index" saves what was read from a folder
  (text, OCR results, semantic vectors, unreadable files) to a .zarsiv file.
  Another computer that adds the same folder, under any path, starts from
  it and reads only the files changed since.
- Network folders: each file is read once over the network, dropped
  connections and files open in another program are retried and listed
  separately if they still fail, and semantic indexing runs after the scan
  instead of slowing it. OneDrive and SharePoint placeholders are no longer
  skipped.
- Large folders scan faster, and thousands of good PDFs no longer fail as
  damaged in very large folders. OCR time limits no longer trip on a busy
  computer.

## 0.5.0 — 2026-11-28

- Word and PowerPoint 97-2003 files (.doc, .ppt) are read without Office or
  LibreOffice. A .ppt gives one page per slide, with its speaker notes.
- Outlook messages (.msg): sender, recipients, date, subject and body, then
  each attachment with its own reader. Signature logos in the body are
  skipped.
- Password-protected or broken files fail on their own with a clear reason.
- The list of bundled open-source components is complete again.

## 0.4.0 — 2026-11-25

- More file types: PowerPoint and OpenDocument presentations, OpenDocument
  text and spreadsheets, RTF, legacy Excel (.xls), HTML, e-mail (.eml) with
  its attachments, and Turkish official documents (UYAP .udf, e-Yazışma
  .eyp; for an encrypted .eyp only its metadata is searchable).
- Timed folder updates: a folder can be indexed only on chosen days and
  hours. Work stops when the window ends and continues in the next one.
- Search operators: required (+, AND/VE), excluded (-, NOT/DEĞİL), OR/VEYA,
  nearby words (NEAR/5, YAKIN/5), wildcards (* and ?), similar spelling
  (word~, word~2) and full-weight synonyms (word&).
- Size filter next to the date filter.
- A "How to search" guide with examples that run on a click.

## 0.3.1 — 2026-11-25

- The installer now works without an internet connection: the Microsoft
  Edge WebView2 Runtime is included and installed only when Windows does not
  already have it.
- The Visual C++ runtime that semantic search needs is shipped next to the
  app, so a clean Windows install no longer misses it.
- Indexing keeps its progress across restarts, and document search returns
  consistent results.

## 0.3.0 — 2026-10-19

First public release.

- English interface next to Turkish; the app follows the Windows language and
  can be switched in Settings.
- Document language for scanned pages: Turkish, English or both. Changing it
  reads earlier scans again in the background.
- English plural and verb forms match their base form in search.
- About page with the Apache-2.0 license, terms of use and every bundled
  open-source component with its license text.
