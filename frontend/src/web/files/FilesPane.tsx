import React, { useCallback, useEffect, useRef, useState } from 'react';
import type { EditorState as SharedEditorState } from '../../server/protocol';
import { api, ApiError } from '../api';
import { useTexts } from '../texts';
import type { CursorInfo, EditorHandle, MergeHandle } from './codemirror';
import { conflictOf, fileApi, FileData, formatSize, TreeEntry } from './fileApi';
import { canFormat, formatCode } from './format';
import { GitPanel } from './GitPanel';
import { useFileIcons } from './icons';

/**
 * The built-in editor: the project's files on the left (live: the agent's changes appear as they happen), tabs and
 * CodeMirror on the right. Saving checks that the file did not change on disk meanwhile; if it did, both versions
 * are shown side by side and nothing is overwritten without asking.
 */

export interface FilesBusEvents {
  'fs-events': Array<{ kind: string; path: string }>;
  'open-file': { path: string; line?: number };
  'reveal': { path: string };
}

export function emit<K extends keyof FilesBusEvents>(bus: EventTarget, type: K, detail: FilesBusEvents[K]): void {
  bus.dispatchEvent(new CustomEvent(type, { detail }));
}

interface Tab {
  path: string;
  kind: 'loading' | 'text' | 'image' | 'binary' | 'too-large' | 'error';
  etag: string | null;
  eol: 'lf' | 'crlf';
  bom: boolean;
  size: number;
  readOnly: boolean;
  dirty: boolean;
  saving: boolean;
  /** The version on disk differs from the one this tab was opened from (or the file is gone). */
  disk?: { etag: string | null; content?: string };
  flash?: boolean;
  error?: string;
}

const LARGE_FILE = 2 * 1024 * 1024;
const ARCHIVE_NAME = /\.(zip|tgz|tar\.gz|tar)$/i;
const baseName = (target: string) => target.split('/').pop() || target;
const parentOf = (target: string) => (target.includes('/') ? target.slice(0, target.lastIndexOf('/')) : '');

let editorModule: Promise<typeof import('./codemirror')> | undefined;
const loadEditor = () => (editorModule ||= import(/* webpackChunkName: "editor" */ './codemirror'));

export function FilesPane({ project, bus, narrow, onEditorState }: { project: string; bus: EventTarget; narrow: boolean; onEditorState: (state: SharedEditorState) => void }) {
  const text = useTexts();
  const icon = useFileIcons();
  const [dirs, setDirs] = useState<Record<string, TreeEntry[]>>({});
  const [expanded, setExpanded] = useState<Set<string>>(new Set(['']));
  const [selected, setSelected] = useState<string | undefined>();
  const [tabs, setTabs] = useState<Tab[]>([]);
  const [active, setActive] = useState<string | undefined>();
  const [treeOpen, setTreeOpen] = useState(true);
  /** The side bar shows the file tree or the Git panel. */
  const [side, setSide] = useState<'files' | 'git'>('files');
  const [prompt, setPrompt] = useState<{ title: string; initial: string; submit: (value: string) => Promise<void> } | undefined>();
  const [conflict, setConflict] = useState<string | undefined>();
  const [error, setError] = useState('');
  const editorHost = useRef<HTMLDivElement>(null);
  const editor = useRef<EditorHandle | undefined>();
  const pendingContent = useRef(new Map<string, string>());
  const pendingLine = useRef(new Map<string, number>());
  const tabsRef = useRef(tabs);
  tabsRef.current = tabs;
  const activeRef = useRef(active);
  activeRef.current = active;
  const cursor = useRef<CursorInfo | undefined>();
  const stateTimer = useRef<number | undefined>();
  const uploadInput = useRef<HTMLInputElement>(null);

  const updateTab = useCallback((target: string, change: Partial<Tab>) => {
    setTabs((current) => current.map((tab) => (tab.path === target ? { ...tab, ...change } : tab)));
  }, []);

  // ===== Editor state for the agent (active file, cursor, selection) =====

  const reportState = useCallback(() => {
    window.clearTimeout(stateTimer.current);
    stateTimer.current = window.setTimeout(() => {
      const current = activeRef.current;
      const open = tabsRef.current.map((tab) => tab.path).sort((a, b) => Number(b === current) - Number(a === current));
      const info = cursor.current;
      onEditorState({
        open,
        active: current && info ? { path: current, ...info } : current ? { path: current, line: 1, column: 1, selection: '', selectionStartLine: 1, selectionEndLine: 1 } : undefined
      });
    }, 400);
  }, [onEditorState]);

  // ===== Tree =====

  const loadDir = useCallback(async (dir: string) => {
    try {
      const entries = await fileApi.tree(project, dir);
      setDirs((current) => ({ ...current, [dir]: entries }));
    } catch (failure: any) {
      if (failure instanceof ApiError && failure.status === 404) {
        setDirs((current) => {
          const next = { ...current };
          delete next[dir];
          return next;
        });
      } else {
        setError(failure?.message || String(failure));
      }
    }
  }, [project]);

  useEffect(() => { void loadDir(''); }, [loadDir]);

  const toggleDir = (dir: string) => {
    setExpanded((current) => {
      const next = new Set(current);
      if (next.has(dir)) next.delete(dir);
      else {
        next.add(dir);
        if (!dirs[dir]) void loadDir(dir);
      }
      return next;
    });
  };

  const revealPath = useCallback(async (target: string) => {
    const parts = target.split('/');
    const chain = parts.slice(0, -1).map((_, index) => parts.slice(0, index + 1).join('/'));
    setExpanded((current) => new Set([...current, '', ...chain]));
    for (const dir of chain) await loadDir(dir);
    setSelected(target);
    setTreeOpen(true);
  }, [loadDir]);

  // ===== Tabs =====

  const ensureEditor = useCallback(async () => {
    if (editor.current) return editor.current;
    const module = await loadEditor();
    if (!editor.current && editorHost.current) {
      editor.current = module.createEditor(editorHost.current, {
        onChange: (id) => {
          const tab = tabsRef.current.find((item) => item.path === id);
          if (tab && !tab.dirty) updateTab(id, { dirty: true });
        },
        onSave: (id) => void saveRef.current(id),
        onFormat: (id) => void formatRef.current(id),
        onCursor: (_id, info) => {
          cursor.current = info;
          reportState();
        }
      });
    }
    return editor.current!;
  }, [reportState, updateTab]);

  const showTab = useCallback(async (target: string) => {
    const tab = tabsRef.current.find((item) => item.path === target);
    if (!tab || tab.kind !== 'text') return;
    const handle = await ensureEditor();
    if (activeRef.current !== target) return;
    handle.show(target, pendingContent.current.get(target) ?? '', { filename: baseName(target), readOnly: tab.readOnly });
    pendingContent.current.delete(target);
    const line = pendingLine.current.get(target);
    if (line) {
      handle.goToLine(line);
      pendingLine.current.delete(target);
    }
  }, [ensureEditor]);

  useEffect(() => {
    if (active) void showTab(active);
    if (narrow && active) setTreeOpen(false);
    reportState();
  }, [active, tabs.find((tab) => tab.path === active)?.kind]);

  const applyFile = useCallback((target: string, data: FileData) => {
    if (data.kind === 'text') {
      pendingContent.current.set(target, data.content);
      updateTab(target, { kind: 'text', etag: data.etag, eol: data.eol, bom: data.bom, size: data.size, readOnly: data.size > LARGE_FILE, dirty: false, disk: undefined, error: undefined });
    } else {
      updateTab(target, { kind: data.kind, etag: data.etag, size: data.size, readOnly: true, dirty: false, disk: undefined });
    }
  }, [updateTab]);

  const openFile = useCallback(async (target: string, line?: number) => {
    if (line) pendingLine.current.set(target, line);
    setSelected(target);
    if (tabsRef.current.some((tab) => tab.path === target)) {
      setActive(target);
      if (line && activeRef.current === target && editor.current) editor.current.goToLine(line);
      return;
    }
    setTabs((current) => [...current, { path: target, kind: 'loading', etag: null, eol: 'lf', bom: false, size: 0, readOnly: true, dirty: false, saving: false }]);
    setActive(target);
    try {
      applyFile(target, await fileApi.read(project, target));
    } catch (failure: any) {
      updateTab(target, { kind: 'error', error: failure?.message || String(failure) });
    }
  }, [project, applyFile, updateTab]);

  /** Closes the given tabs; asks once when some of them have unsaved changes. */
  const closeTabs = (targets: string[]) => {
    const dirty = tabsRef.current.filter((item) => item.dirty && targets.includes(item.path));
    if (dirty.length === 1 && !window.confirm(text('closeUnsaved', { name: baseName(dirty[0].path) }))) return;
    if (dirty.length > 1 && !window.confirm(text('closeUnsavedMany', { count: dirty.length }))) return;
    for (const target of targets) {
      editor.current?.close(target);
      pendingContent.current.delete(target);
    }
    const remaining = tabsRef.current.filter((item) => !targets.includes(item.path));
    setTabs(remaining);
    if (activeRef.current && targets.includes(activeRef.current)) setActive(remaining[remaining.length - 1]?.path);
  };
  const closeTab = (target: string) => closeTabs([target]);

  const [tabMenu, setTabMenu] = useState<{ x: number; y: number; path: string } | undefined>();
  const tabMenuItems = (target: string) => {
    const paths = tabs.map((tab) => tab.path);
    const items: Array<[string, string[]]> = [
      [text('close'), [target]],
      [text('closeOthers'), paths.filter((item) => item !== target)],
      [text('closeRight'), paths.slice(paths.indexOf(target) + 1)],
      [text('closeSaved'), tabs.filter((tab) => !tab.dirty).map((tab) => tab.path)],
      [text('closeAll'), paths]
    ];
    return items;
  };

  // ===== Saving and conflicts =====

  const save = async (target: string, options: { content?: string; etag?: string | null } = {}) => {
    const tab = tabsRef.current.find((item) => item.path === target);
    if (!tab || tab.kind !== 'text' || tab.saving) return;
    const content = options.content ?? editor.current?.content(target);
    if (content === undefined) return;
    updateTab(target, { saving: true });
    try {
      const result = await fileApi.write(project, { path: target, content, etag: options.etag !== undefined ? options.etag : tab.disk && tab.disk.etag === null && !tab.etag ? null : tab.etag, eol: tab.eol, bom: tab.bom });
      updateTab(target, { saving: false, dirty: false, etag: result.etag, disk: undefined });
    } catch (failure) {
      const disk = conflictOf(failure);
      if (disk) {
        updateTab(target, { saving: false, disk });
        setConflict(target);
      } else {
        updateTab(target, { saving: false });
        setError((failure as Error)?.message || String(failure));
      }
    }
  };
  const saveRef = useRef(save);
  saveRef.current = save;

  /** Prettier on the open file: an edit like any other (modified, undoable), never a silent save. */
  const format = async (target: string) => {
    const tab = tabsRef.current.find((item) => item.path === target);
    const content = editor.current?.content(target);
    if (!tab || tab.kind !== 'text' || tab.readOnly || content === undefined) return;
    if (!canFormat(baseName(target))) return setError(text('noFormatter'));
    try {
      const formatted = await formatCode(baseName(target), content);
      if (formatted !== content && editor.current?.content(target) === content) editor.current.edit(target, formatted);
    } catch (failure: any) {
      setError(text('formatFailed', { name: baseName(target), message: String(failure?.message || failure).split('\n')[0] }));
    }
  };
  const formatRef = useRef(format);
  formatRef.current = format;

  /** Empties the file in the editor (undoable, unsaved until Save). */
  const clearFile = (target: string) => {
    if (!window.confirm(text('clearFileConfirm', { name: baseName(target) }))) return;
    editor.current?.edit(target, '');
    editor.current?.focus();
  };

  /** The file changed on disk: an unmodified tab follows it; a modified one shows a warning and keeps your text. */
  const refreshFromDisk = useCallback(async (target: string, deleted: boolean) => {
    const tab = tabsRef.current.find((item) => item.path === target);
    if (!tab || tab.kind === 'loading') return;
    if (deleted) {
      updateTab(target, { disk: { etag: null } });
      return;
    }
    let data: FileData;
    try {
      data = await fileApi.read(project, target);
    } catch {
      return;
    }
    const latest = tabsRef.current.find((item) => item.path === target);
    if (!latest || data.etag === latest.etag) {
      if (latest?.disk) updateTab(target, { disk: undefined });
      return;
    }
    if (latest.kind !== 'text' || data.kind !== 'text') {
      applyFile(target, data);
      return;
    }
    if (latest.dirty) {
      updateTab(target, { disk: { etag: data.etag, content: data.content } });
      return;
    }
    if (editor.current?.content(target) !== undefined) editor.current.replace(target, data.content);
    else pendingContent.current.set(target, data.content);
    updateTab(target, { etag: data.etag, eol: data.eol, bom: data.bom, size: data.size, disk: undefined, flash: true });
    window.setTimeout(() => updateTab(target, { flash: false }), 2500);
  }, [project, applyFile, updateTab]);

  // ===== Events from the server =====

  useEffect(() => {
    const onFs = (event: Event) => {
      const events = (event as CustomEvent<FilesBusEvents['fs-events']>).detail;
      const parents = new Set<string>();
      const changed = new Map<string, boolean>();
      for (const item of events) {
        parents.add(parentOf(item.path));
        if (item.kind === 'change' || item.kind === 'add') changed.set(item.path, false);
        if (item.kind === 'unlink') changed.set(item.path, true);
      }
      setDirs((current) => {
        for (const dir of parents) if (current[dir]) void loadDir(dir);
        return current;
      });
      for (const [target, deleted] of changed) {
        if (tabsRef.current.some((tab) => tab.path === target)) void refreshFromDisk(target, deleted);
      }
    };
    const onRewritten = () => { for (const tab of tabsRef.current) void refreshFromDisk(tab.path, false); };
    const onOpen = (event: Event) => {
      const { path: target, line } = (event as CustomEvent<FilesBusEvents['open-file']>).detail;
      void openFile(target, line);
      void revealPath(target);
    };
    const onReveal = (event: Event) => void revealPath((event as CustomEvent<FilesBusEvents['reveal']>).detail.path);
    bus.addEventListener('fs-events', onFs);
    bus.addEventListener('files-changed', onRewritten);
    bus.addEventListener('open-file', onOpen);
    bus.addEventListener('reveal', onReveal);
    return () => {
      bus.removeEventListener('fs-events', onFs);
      bus.removeEventListener('files-changed', onRewritten);
      bus.removeEventListener('open-file', onOpen);
      bus.removeEventListener('reveal', onReveal);
    };
  }, [bus, loadDir, openFile, refreshFromDisk, revealPath]);

  useEffect(() => () => editor.current?.destroy(), []);

  // ===== File operations =====

  const targetDir = () => {
    if (!selected) return '';
    const entry = Object.values(dirs).flat().find((item) => item.path === selected);
    return entry?.dir ? selected : parentOf(selected);
  };

  const run = async (work: () => Promise<unknown>) => {
    setError('');
    try {
      await work();
    } catch (failure: any) {
      setError(failure?.message || String(failure));
    }
  };

  const newEntry = (kind: 'create-file' | 'mkdir', dir = targetDir()) => setPrompt({
    title: text(kind === 'mkdir' ? 'newFolder' : 'newFile'),
    initial: '',
    submit: async (name) => {
      const target = dir ? `${dir}/${name}` : name;
      await fileApi.operation(project, { op: kind, path: target });
      setExpanded((current) => new Set([...current, dir]));
      await loadDir(dir);
      if (kind === 'create-file') void openFile(target);
    }
  });

  const renameEntry = (entry: TreeEntry) => setPrompt({
    title: text('rename'),
    initial: entry.name,
    submit: async (name) => {
      const parent = parentOf(entry.path);
      const target = parent ? `${parent}/${name}` : name;
      if (tabsRef.current.some((tab) => (tab.path === entry.path || tab.path.startsWith(`${entry.path}/`)) && tab.dirty)) throw new Error(text('closeUnsaved', { name: entry.name }));
      await fileApi.operation(project, { op: 'rename', path: entry.path, to: target });
      for (const tab of tabsRef.current.filter((item) => item.path === entry.path || item.path.startsWith(`${entry.path}/`))) {
        editor.current?.close(tab.path);
      }
      setTabs((current) => current.filter((tab) => tab.path !== entry.path && !tab.path.startsWith(`${entry.path}/`)));
      await loadDir(parent);
      if (!entry.dir) void openFile(target);
    }
  });

  const extractEntry = (entry: TreeEntry) => void run(async () => {
    const result = await api<{ folder: string }>('POST', `/api/projects/${encodeURIComponent(project)}/fs`, { op: 'extract', path: entry.path });
    const parent = parentOf(entry.path);
    setExpanded((current) => new Set([...current, parent, result.folder]));
    await loadDir(parent);
    await loadDir(result.folder);
    setSelected(result.folder);
  });

  const deleteEntry = (entry: TreeEntry) => {
    if (!window.confirm(text('moveToTrash', { name: entry.name }))) return;
    void run(async () => {
      await fileApi.operation(project, { op: 'delete', path: entry.path });
      await loadDir(parentOf(entry.path));
    });
  };

  const uploadFiles = async (files: FileList | File[], dir = targetDir()) => {
    for (const file of Array.from(files)) {
      await run(async () => {
        try {
          await fileApi.upload(project, dir, file);
        } catch (failure) {
          if (failure instanceof ApiError && failure.status === 409 && window.confirm(text('replaceExisting', { name: file.name }))) await fileApi.upload(project, dir, file, true);
          else throw failure;
        }
      });
    }
    setExpanded((current) => new Set([...current, dir]));
    await loadDir(dir);
  };

  // ===== Rendering =====

  const renderDir = (dir: string, depth: number): React.ReactNode => {
    const entries = dirs[dir];
    if (!entries) return <div className="fx-row fx-muted" style={{ paddingLeft: 12 + depth * 14 }}>{text('loading')}</div>;
    if (entries.length === 0 && dir === '') return <div className="fx-row fx-muted">{text('emptyProject')}</div>;
    return entries.map((entry) => {
      const open = expanded.has(entry.path);
      const tab = tabs.find((item) => item.path === entry.path);
      return <React.Fragment key={entry.path}>
        <div
          className={`fx-row${selected === entry.path ? ' fx-selected' : ''}${entry.ignored ? ' fx-ignored' : ''}`}
          style={{ paddingLeft: 8 + depth * 14 }}
          title={entry.path}
          onClick={() => { setSelected(entry.path); if (entry.dir) toggleDir(entry.path); else void openFile(entry.path); }}
          onDragOver={(event) => { if (entry.dir) event.preventDefault(); }}
          onDrop={(event) => { if (!entry.dir || !event.dataTransfer.files.length) return; event.preventDefault(); void uploadFiles(event.dataTransfer.files, entry.path); }}
        >
          <span className="fx-twisty">{entry.dir ? (open ? '▾' : '▸') : ''}</span>
          {icon && <img className="fx-icon" src={icon(entry.name, entry.dir ? (open ? 'folder-open' : 'folder') : 'file')} alt="" draggable={false} />}
          <span className="fx-name">{entry.name}{entry.link ? ' ↗' : ''}</span>
          {tab?.dirty && <span className="fx-dot" title={text('modified')} />}
          <span className="fx-actions" onClick={(event) => event.stopPropagation()}>
            {entry.dir && <button title={text('newFile')} onClick={() => newEntry('create-file', entry.path)}>＋</button>}
            {!entry.dir && <a title={text('download')} href={fileApi.rawUrl(project, entry.path, true)} download>⤓</a>}
            {entry.dir && <a title={text('downloadZip')} href={`/api/projects/${encodeURIComponent(project)}/archive?path=${encodeURIComponent(entry.path)}`} download>⤓</a>}
            {!entry.dir && ARCHIVE_NAME.test(entry.name) && <button title={text('extract')} onClick={() => extractEntry(entry)}>📦</button>}
            <button title={text('rename')} onClick={() => renameEntry(entry)}>✎</button>
            <button title={text('delete')} onClick={() => deleteEntry(entry)}>🗑</button>
          </span>
        </div>
        {entry.dir && open && renderDir(entry.path, depth + 1)}
      </React.Fragment>;
    });
  };

  const current = tabs.find((tab) => tab.path === active);

  return <div className={`fx-pane${narrow ? ' fx-narrow' : ''}${treeOpen ? ' fx-tree-open' : ''}`}>
    <aside className="fx-tree" onDragOver={(event) => event.preventDefault()} onDrop={(event) => { if (!event.dataTransfer.files.length) return; event.preventDefault(); void uploadFiles(event.dataTransfer.files, ''); }}>
      <div className="fx-toolbar">
        <div className="fx-side-tabs" role="tablist">
          <button role="tab" aria-selected={side === 'files'} className={side === 'files' ? 'fx-side-on' : ''} onClick={() => setSide('files')}>{text('explorer')}</button>
          <button role="tab" aria-selected={side === 'git'} className={side === 'git' ? 'fx-side-on' : ''} onClick={() => setSide('git')}>{text('git')}</button>
        </div>
        <span className="aw-grow" />
        {side === 'files' && <>
          <button className="btn btn-small btn-quiet" title={text('newFile')} onClick={() => newEntry('create-file')}>＋</button>
          <button className="btn btn-small btn-quiet" title={text('newFolder')} onClick={() => newEntry('mkdir')}>📁</button>
          <button className="btn btn-small btn-quiet" title={text('upload')} onClick={() => uploadInput.current?.click()}>⤒</button>
          <a className="btn btn-small btn-quiet" title={text('downloadZipHint')} href={`/api/projects/${encodeURIComponent(project)}/archive`} download>⤓</a>
          <button className="btn btn-small btn-quiet" title={text('refresh')} onClick={() => { for (const dir of Object.keys(dirs)) void loadDir(dir); }}>↻</button>
        </>}
        <input ref={uploadInput} type="file" multiple hidden onChange={(event) => { if (event.target.files?.length) void uploadFiles(event.target.files); event.target.value = ''; }} />
      </div>
      {side === 'files'
        ? <div className="fx-list">{renderDir('', 0)}</div>
        : <GitPanel project={project} bus={bus} visible={side === 'git'} onOpenFile={(target) => void openFile(target)} />}
    </aside>
    <section className="fx-editor">
      <div className="fx-tabs">
        {narrow && <button className="btn btn-small btn-quiet fx-tree-toggle" onClick={() => setTreeOpen(!treeOpen)}>☰ {text('showFiles')}</button>}
        {tabs.map((tab) => <div key={tab.path} className={`fx-tab${tab.path === active ? ' fx-tab-active' : ''}`} title={tab.path} onClick={() => setActive(tab.path)} onContextMenu={(event) => { event.preventDefault(); setTabMenu({ x: event.clientX, y: event.clientY, path: tab.path }); }} onAuxClick={(event) => { if (event.button === 1) closeTab(tab.path); }}>
          {icon && <img className="fx-icon" src={icon(baseName(tab.path), 'file')} alt="" draggable={false} />}
          <span className="fx-tab-name">{baseName(tab.path)}</span>
          {tab.dirty ? <span className="fx-dot" title={text('modified')} /> : null}
          <button className="fx-tab-close" onClick={(event) => { event.stopPropagation(); closeTab(tab.path); }} aria-label={text('close')}>×</button>
        </div>)}
      </div>
      {tabMenu && <div className="fx-menu-backdrop" onClick={() => setTabMenu(undefined)} onContextMenu={(event) => { event.preventDefault(); setTabMenu(undefined); }} onKeyDown={(event) => { if (event.key === 'Escape') setTabMenu(undefined); }}>
        <div className="aw-menu fx-tab-menu" role="menu" style={{ left: Math.min(tabMenu.x, window.innerWidth - 230), top: tabMenu.y }}>
          {tabMenuItems(tabMenu.path).map(([label, targets], index) => <button key={label} role="menuitem" autoFocus={index === 0} disabled={targets.length === 0} onClick={() => closeTabs(targets)}>{label}</button>)}
          {navigator.clipboard && <button role="menuitem" onClick={() => void navigator.clipboard.writeText(tabMenu.path)}>{text('copyPath')}</button>}
        </div>
      </div>}
      {error && <p className="aw-error fx-banner" onClick={() => setError('')}>{error}</p>}
      {current && <div className="fx-status">
        <span className="fx-path">{current.path}</span>
        {current.flash && <span className="aw-badge aw-badge-working">{text('updatedOnDisk')}</span>}
        <span className="aw-grow" />
        {current.kind === 'text' && <>
          <span className="aw-muted aw-small">{current.eol.toUpperCase()}{current.bom ? ' BOM' : ''}</span>
          <button className="btn btn-small btn-quiet" title={text('formatHint')} disabled={current.readOnly || !canFormat(baseName(current.path))} onClick={() => void format(current.path)}>{text('format')}</button>
          <button className="btn btn-small btn-quiet" title={text('clearFileHint')} disabled={current.readOnly} onClick={() => clearFile(current.path)}>{text('clearFile')}</button>
          <button className="btn btn-small btn-primary" disabled={current.readOnly || current.saving || (!current.dirty && !current.disk)} onClick={() => void save(current.path)}>{current.saving ? text('saving') : text('save')}</button>
        </>}
      </div>}
      {current?.disk && <div className="aw-warning fx-banner">
        {current.disk.etag === null ? text('deletedOnDisk') : text('changedOnDisk')}
        {current.disk.etag !== null && <>
          <button className="btn btn-small" onClick={() => setConflict(current.path)}>{text('compare')}</button>
          <button className="btn btn-small btn-quiet" onClick={() => { editor.current?.replace(current.path, current.disk!.content ?? ''); updateTab(current.path, { etag: current.disk!.etag, dirty: false, disk: undefined }); }}>{text('reload')}</button>
        </>}
      </div>}
      {current?.kind === 'text' && current.readOnly && current.size > LARGE_FILE && <div className="aw-warning fx-banner">
        {text('readOnlyLarge', { size: formatSize(current.size) })}
        <button className="btn btn-small" onClick={() => { editor.current?.setReadOnly(current.path, false); updateTab(current.path, { readOnly: false }); }}>{text('editAnyway')}</button>
      </div>}
      <div className="fx-body">
        <div ref={editorHost} className="fx-cm" style={{ display: current?.kind === 'text' ? 'block' : 'none' }} />
        {!current && <div className="fx-empty aw-muted">{text('openFileHint')}</div>}
        {current?.kind === 'loading' && <div className="fx-empty aw-muted">{text('loading')}</div>}
        {current?.kind === 'error' && <div className="fx-empty"><p className="aw-error">{current.error}</p></div>}
        {current?.kind === 'image' && <div className="fx-empty"><img className="fx-image" src={`${fileApi.rawUrl(project, current.path)}&v=${current.etag}`} alt={current.path} /></div>}
        {(current?.kind === 'binary' || current?.kind === 'too-large') && <div className="fx-empty">
          <p className="aw-muted">{text(current.kind === 'binary' ? 'binaryFile' : 'tooLarge', { size: formatSize(current.size) })}</p>
          <a className="btn" href={fileApi.rawUrl(project, current.path, true)} download>{text('download')}</a>
        </div>}
      </div>
    </section>
    {prompt && <NamePrompt {...prompt} onClose={() => setPrompt(undefined)} />}
    {conflict && tabs.some((tab) => tab.path === conflict) && <ConflictDialog
      path={conflict}
      mine={editor.current?.content(conflict) ?? ''}
      disk={tabs.find((tab) => tab.path === conflict)!.disk}
      onSaveMine={(content) => {
        const disk = tabsRef.current.find((tab) => tab.path === conflict)?.disk;
        editor.current?.replace(conflict, content);
        setConflict(undefined);
        void save(conflict, { content, etag: disk?.etag ?? null });
      }}
      onUseDisk={(content, etag) => {
        editor.current?.replace(conflict, content);
        updateTab(conflict, { etag, dirty: false, disk: undefined });
        setConflict(undefined);
      }}
      onClose={() => setConflict(undefined)}
    />}
  </div>;
}

function NamePrompt({ title, initial, submit, onClose }: { title: string; initial: string; submit: (value: string) => Promise<void>; onClose: () => void }) {
  const text = useTexts();
  const [value, setValue] = useState(initial);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  return <div className="aw-overlay" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
    <form className="aw-card aw-dialog" onSubmit={async (event) => {
      event.preventDefault();
      const name = value.trim();
      if (!name || /[\\/]/.test(name) || name === '.' || name === '..') return setError(text('name'));
      setBusy(true);
      try {
        await submit(name);
        onClose();
      } catch (failure: any) {
        setError(failure?.message || String(failure));
      } finally {
        setBusy(false);
      }
    }}>
      <h2>{title}</h2>
      <input autoFocus value={value} onChange={(event) => setValue(event.target.value)} spellCheck={false} onFocus={(event) => event.target.select()} />
      {error && <p className="aw-error">{error}</p>}
      <div className="aw-actions">
        <button type="button" className="btn" onClick={onClose}>{text('cancel')}</button>
        <button className="btn btn-primary" disabled={busy || !value.trim()}>{text('ok')}</button>
      </div>
    </form>
  </div>;
}

/** Your unsaved version next to the one on disk; nothing is written until you choose. */
function ConflictDialog({ path: target, mine, disk, onSaveMine, onUseDisk, onClose }: {
  path: string;
  mine: string;
  disk?: { etag: string | null; content?: string };
  onSaveMine: (content: string) => void;
  onUseDisk: (content: string, etag: string) => void;
  onClose: () => void;
}) {
  const text = useTexts();
  const host = useRef<HTMLDivElement>(null);
  const merge = useRef<MergeHandle | undefined>();
  const deleted = !disk || disk.etag === null || disk.content === undefined;
  useEffect(() => {
    if (deleted) return;
    let live = true;
    void loadEditor().then((module) => {
      if (live && host.current) merge.current = module.createMerge(host.current, mine, disk!.content!, baseName(target));
    });
    return () => {
      live = false;
      merge.current?.destroy();
    };
  }, []);
  return <div className="aw-overlay">
    <div className="aw-card aw-dialog aw-wide fx-conflict">
      <h2>{text('conflictTitle', { name: baseName(target) })}</h2>
      <p className="aw-muted aw-small">{deleted ? text('conflictDeleted') : text('conflictIntro')}</p>
      {!deleted && <div ref={host} className="fx-merge" />}
      <div className="aw-actions">
        <button className="btn" onClick={onClose}>{text('cancel')}</button>
        {!deleted && <button className="btn" onClick={() => onUseDisk(disk!.content!, disk!.etag!)}>{text('useDisk')}</button>}
        <button className="btn btn-primary" onClick={() => onSaveMine(merge.current?.mine() ?? mine)}>{text('saveMine')}</button>
      </div>
    </div>
  </div>;
}
