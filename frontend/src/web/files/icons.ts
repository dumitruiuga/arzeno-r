import { useEffect, useState } from 'react';

/**
 * File and folder icons from the Material Icon Theme (the VS Code extension's icons, MIT; see
 * /assets/icons/LICENSE.txt). The build copies the SVGs and a manifest; the same rules as in VS Code pick the icon:
 * the exact file name first, then the longest extension (spec.ts before ts), then the language, then the default.
 */

interface IconTable {
  fileExtensions: Record<string, string>;
  fileNames: Record<string, string>;
  folderNames: Record<string, string>;
  folderNamesExpanded: Record<string, string>;
  languageIds: Record<string, string>;
}

interface Manifest extends IconTable {
  file: string;
  folder: string;
  folderExpanded: string;
  light: IconTable;
}

/** Extensions VS Code maps through a language id rather than through fileExtensions. */
const LANGUAGE_OF: Record<string, string> = {
  js: 'javascript', mjs: 'javascript', cjs: 'javascript', ts: 'typescript', mts: 'typescript', cts: 'typescript',
  py: 'python', html: 'html', htm: 'html', css: 'css', json: 'json', md: 'markdown', java: 'java', c: 'c', h: 'c',
  cpp: 'cpp', cc: 'cpp', hpp: 'cpp', cs: 'csharp', go: 'go', rs: 'rust', php: 'php', rb: 'ruby', sh: 'shellscript',
  bash: 'shellscript', sql: 'sql', yml: 'yaml', yaml: 'yaml', xml: 'xml', ps1: 'powershell', kt: 'kotlin',
  swift: 'swift', vue: 'vue', dart: 'dart', lua: 'lua', r: 'r', scss: 'scss', less: 'less', bat: 'bat', fs: 'fsharp'
};

declare const __MATERIAL_ICONS_VERSION__: string;

let manifest: Promise<Manifest | undefined> | undefined;
function loadManifest(): Promise<Manifest | undefined> {
  if (!manifest) manifest = fetch(`/assets/icons/manifest-${__MATERIAL_ICONS_VERSION__}.json`).then((response) => (response.ok ? response.json() : undefined)).catch(() => undefined);
  return manifest;
}

const isLight = () => typeof document !== 'undefined' && document.documentElement.dataset.theme === 'light';

function pick(table: IconTable, light: IconTable | undefined, key: keyof IconTable, name: string): string | undefined {
  return (light && isLight() ? light[key][name] : undefined) ?? table[key][name];
}

export function iconFile(icons: Manifest, name: string, kind: 'file' | 'folder' | 'folder-open'): string {
  const lower = name.toLowerCase();
  const light = icons.light;
  if (kind !== 'file') {
    const open = kind === 'folder-open';
    return pick(icons, light, open ? 'folderNamesExpanded' : 'folderNames', lower) || (open ? icons.folderExpanded : icons.folder);
  }
  const byName = pick(icons, light, 'fileNames', lower);
  if (byName) return byName;
  const parts = lower.split('.');
  for (let index = 1; index < parts.length; index++) {
    const extension = parts.slice(index).join('.');
    const byExtension = pick(icons, light, 'fileExtensions', extension);
    if (byExtension) return byExtension;
  }
  const language = LANGUAGE_OF[parts[parts.length - 1]];
  return (language && pick(icons, light, 'languageIds', language)) || icons.file;
}

/** A function giving the icon URL for a name, or undefined until the manifest has loaded (show no icon then). */
export function useFileIcons(): ((name: string, kind: 'file' | 'folder' | 'folder-open') => string) | undefined {
  const [icons, setIcons] = useState<Manifest | undefined>();
  useEffect(() => {
    let live = true;
    void loadManifest().then((value) => { if (live) setIcons(value); });
    return () => { live = false; };
  }, []);
  return icons ? (name, kind) => `/assets/icons/${iconFile(icons, name, kind)}.svg` : undefined;
}
