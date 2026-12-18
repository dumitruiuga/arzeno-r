/** Line-based diff used by the chat UI (file-change cards, approvals and change totals). */
export type DiffLineType = 'add' | 'del' | 'ctx';

export interface DiffLine {
  type: DiffLineType;
  text: string;
  oldNo?: number;
  newNo?: number;
}

export interface DiffHunk {
  lines: DiffLine[];
  /** Number of unchanged lines hidden before this hunk. */
  skippedBefore: number;
}

const MAX_LCS_CELLS = 4_000_000;

function splitLines(text: string): string[] {
  if (!text) return [];
  const lines = text.replace(/\r\n/g, '\n').split('\n');
  if (lines.length > 1 && lines[lines.length - 1] === '') lines.pop();
  return lines;
}

/** Computes a minimal line diff (common prefix/suffix trimming + LCS on the changed middle). */
export function diffLines(oldText: string, newText: string): DiffLine[] {
  const a = splitLines(oldText);
  const b = splitLines(newText);
  let start = 0;
  while (start < a.length && start < b.length && a[start] === b[start]) start++;
  let endA = a.length;
  let endB = b.length;
  while (endA > start && endB > start && a[endA - 1] === b[endB - 1]) { endA--; endB--; }

  const result: DiffLine[] = [];
  for (let index = 0; index < start; index++) result.push({ type: 'ctx', text: a[index], oldNo: index + 1, newNo: index + 1 });

  const midA = a.slice(start, endA);
  const midB = b.slice(start, endB);
  const n = midA.length;
  const m = midB.length;
  if (n > 0 && m > 0 && n * m <= MAX_LCS_CELLS) {
    // LCS table stored as rows of Uint32Array (suffix lengths).
    const table: Uint32Array[] = Array.from({ length: n + 1 }, () => new Uint32Array(m + 1));
    for (let i = n - 1; i >= 0; i--) {
      for (let j = m - 1; j >= 0; j--) {
        table[i][j] = midA[i] === midB[j] ? table[i + 1][j + 1] + 1 : Math.max(table[i + 1][j], table[i][j + 1]);
      }
    }
    let i = 0;
    let j = 0;
    while (i < n || j < m) {
      if (i < n && j < m && midA[i] === midB[j]) {
        result.push({ type: 'ctx', text: midA[i], oldNo: start + i + 1, newNo: start + j + 1 });
        i++; j++;
      } else if (i < n && (j >= m || table[i + 1][j] >= table[i][j + 1])) {
        // On ties remove first, so a replaced block reads "- old / + new" like git's unified diff.
        result.push({ type: 'del', text: midA[i], oldNo: start + i + 1 });
        i++;
      } else {
        result.push({ type: 'add', text: midB[j], newNo: start + j + 1 });
        j++;
      }
    }
  } else {
    midA.forEach((text, index) => result.push({ type: 'del', text, oldNo: start + index + 1 }));
    midB.forEach((text, index) => result.push({ type: 'add', text, newNo: start + index + 1 }));
  }

  for (let index = 0; index < a.length - endA; index++) {
    result.push({ type: 'ctx', text: a[endA + index], oldNo: endA + index + 1, newNo: endB + index + 1 });
  }
  return result;
}

/** Groups a diff into hunks with `context` unchanged lines around each change. */
export function toHunks(lines: DiffLine[], context = 3): DiffHunk[] {
  const changed = lines.map((line, index) => line.type !== 'ctx' ? index : -1).filter((index) => index >= 0);
  if (changed.length === 0) return [];
  const hunks: DiffHunk[] = [];
  let from = Math.max(0, changed[0] - context);
  let to = Math.min(lines.length - 1, changed[0] + context);
  let lastEnd = -1;
  const flush = () => {
    hunks.push({ lines: lines.slice(from, to + 1), skippedBefore: from - (lastEnd + 1) });
    lastEnd = to;
  };
  for (const index of changed.slice(1)) {
    if (index - context <= to + 1) {
      to = Math.min(lines.length - 1, index + context);
    } else {
      flush();
      from = Math.max(0, index - context);
      to = Math.min(lines.length - 1, index + context);
    }
  }
  flush();
  return hunks;
}

export function diffStats(oldText: string, newText: string): { added: number; removed: number } {
  return diffLines(oldText, newText).reduce((stats, line) => ({
    added: stats.added + (line.type === 'add' ? 1 : 0),
    removed: stats.removed + (line.type === 'del' ? 1 : 0)
  }), { added: 0, removed: 0 });
}
