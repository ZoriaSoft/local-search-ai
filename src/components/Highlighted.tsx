import type { Range } from "../api/types";

/** Renders text with <mark> around UTF-16 ranges; never uses innerHTML. */
export function Highlighted({
  text,
  ranges,
  activeIndex,
}: {
  text: string;
  ranges: Range[];
  activeIndex?: number | null;
}) {
  const parts: React.ReactNode[] = [];
  let cursor = 0;
  let matchIdx = 0;
  const sorted = [...ranges].sort((a, b) => a[0] - b[0]);
  sorted.forEach(([start, end], i) => {
    if (start < cursor || end > text.length || end <= start) return;
    if (start > cursor) parts.push(text.slice(cursor, start));
    const current = activeIndex !== undefined && activeIndex !== null && matchIdx === activeIndex;
    parts.push(
      <mark key={i} className={current ? "current-hit" : undefined} data-hit={current ? "current" : undefined}>
        {text.slice(start, end)}
      </mark>,
    );
    matchIdx += 1;
    cursor = end;
  });
  if (cursor < text.length) parts.push(text.slice(cursor));
  return <>{parts}</>;
}
