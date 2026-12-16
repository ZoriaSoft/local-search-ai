// Which preview pages of an archive start one of the files inside it: page 1
// lists the archive's files, and each file read from it starts with its own
// name (or, when it could not be read, an error that starts with its name).
// The app opens the file a page belongs to; this only decides where the
// "open this file" button goes.

export interface PageLike {
  index: number;
  text: string;
  error: string | null;
}

function baseName(path: string): string {
  return path.slice(Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\")) + 1);
}

/** Indices of the pages that start a file inside the archive. */
export function memberStarts(pages: readonly PageLike[]): Set<number> {
  const starts = new Set<number>();
  const listing = pages[0];
  if (!listing || listing.error !== null) return starts;
  const names = new Set<string>();
  for (const line of listing.text.split("\n")) {
    if (!line || line.endsWith("/") || line.endsWith("\\")) continue;
    names.add(line);
    names.add(baseName(line));
  }
  for (const page of pages.slice(1)) {
    const head = page.error !== null ? page.error.split(": ")[0] : page.text.split("\n\n")[0];
    if (head !== undefined && names.has(head)) starts.add(page.index);
  }
  return starts;
}
