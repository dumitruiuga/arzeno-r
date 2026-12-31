import type { TreeEntry } from './fileApi';

/** The file tree's rules that need no page: sorting, names for copies, and reading what was dropped. */

export type SortKey = 'name' | 'modified' | 'size' | 'type';

const byName = (a: TreeEntry, b: TreeEntry) => a.name.localeCompare(b.name, undefined, { sensitivity: 'base', numeric: true });
const extension = (name: string) => (name.lastIndexOf('.') > 0 ? name.slice(name.lastIndexOf('.') + 1).toLowerCase() : '');

/** Folders first, then by the chosen key (newest and largest first), then by name. */
export function sortEntries(entries: TreeEntry[], key: SortKey, hideIgnored: boolean): TreeEntry[] {
  const order = (a: TreeEntry, b: TreeEntry) => key === 'modified' ? b.mtime - a.mtime
    : key === 'size' && !a.dir ? b.size - a.size
      : key === 'type' ? extension(a.name).localeCompare(extension(b.name))
        : 0;
  return entries.filter((entry) => !hideIgnored || !entry.ignored).sort((a, b) => Number(b.dir) - Number(a.dir) || order(a, b) || byName(a, b));
}

/** `name` when it is free, else "name copy.ext", "name copy 2.ext"… (`taken`: the folder's names in lower case). */
export function copyName(name: string, taken: Set<string>): string {
  if (!taken.has(name.toLowerCase())) return name;
  const dot = name.indexOf('.', 1);
  const [stem, end] = dot > 0 ? [name.slice(0, dot), name.slice(dot)] : [name, ''];
  const clean = stem.replace(/ copy(?: \d+)?$/, '');
  for (let index = 1; ; index++) {
    const candidate = `${clean} copy${index > 1 ? ` ${index}` : ''}${end}`;
    if (!taken.has(candidate.toLowerCase())) return candidate;
  }
}

/** Without the paths that are inside another one of them: moving or deleting the folder already covers those. */
export function topmost(paths: string[]): string[] {
  const all = new Set(paths);
  return [...all].filter((item) => !item.split('/').some((_, index, parts) => index > 0 && all.has(parts.slice(0, index).join('/'))));
}

/** The files of a drop from the computer, with the folder each was in (a dropped folder is read whole). */
export async function droppedFiles(data: DataTransfer): Promise<Array<{ file: File; dir: string }>> {
  // Read before the first await: the browser empties the list once the drop event is over.
  const entries = Array.from(data.items).filter((item) => item.kind === 'file').map((item) => item.webkitGetAsEntry?.() ?? null);
  const plain = Array.from(data.files);
  if (!entries.length || entries.some((entry) => !entry)) return plain.map((file) => ({ file, dir: '' }));
  const result: Array<{ file: File; dir: string }> = [];
  const walk = async (entry: FileSystemEntry, dir: string): Promise<void> => {
    if (entry.isFile) {
      result.push({ file: await new Promise<File>((resolve, reject) => (entry as FileSystemFileEntry).file(resolve, reject)), dir });
      return;
    }
    const reader = (entry as FileSystemDirectoryEntry).createReader();
    for (;;) {
      // A folder is read in pieces of up to 100 entries.
      const piece = await new Promise<FileSystemEntry[]>((resolve, reject) => reader.readEntries(resolve, reject));
      if (!piece.length) return;
      for (const child of piece) await walk(child, dir ? `${dir}/${entry.name}` : entry.name);
    }
  };
  for (const entry of entries) await walk(entry!, '');
  return result;
}
