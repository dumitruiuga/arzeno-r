import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type { EditorState as SharedEditorState } from '../../server/protocol';
import { useTexts } from '../texts';
import type { CursorInfo, EditorHandle, MergeHandle } from './codemirror';
import { conflictOf, fileApi, FileData, formatSize } from './fileApi';
import { FileTree, FileTreeHandle } from './FileTree';
import { canFormat, formatCode } from './format';
import { GitPanel } from './GitPanel';
import { useFileIcons } from './icons';
import { IconX } from '../../webview/Icons';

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
const TREE_WIDTH_KEY = 'arzeno.files.treeWidth';
/** Below this width the tree lies over the editor instead of beside it. */
const NARROW_PANE = 560;
const baseName = (target: string) => target.split('/').pop() || target;

let editorModule: Promise<typeof import('./codemirror')> | undefined;
const loadEditor = () => (editorModule ||= import(/* webpackChunkName: "editor" */ './codemirror'));

export function FilesPane({ project, bus, onEditorState, onAddToChat }: { project: string; bus: EventTarget; onEditorState: (state: SharedEditorState) => void; onAddToChat: (path: string, kind: 'file' | 'folder') => void }) {
  const text = useTexts();
  const icon = useFileIcons();
  const pane = useRef<HTMLDivElement>(null);
  const tree = useRef<FileTreeHandle>(null);
  const [paneWidth, setPaneWidth] = useState(0);
  const narrow = paneWidth > 0 && paneWidth < NARROW_PANE;
  const narrowRef = useRef(narrow);
  narrowRef.current = narrow;
  const [treeWidth, setTreeWidth] = useState(() => { try { return Number(localStorage.getItem(TREE_WIDTH_KEY)) || 260; } catch { return 260; } });
  const [tabs, setTabs] = useState<Tab[]>([]);
  const [active, setActive] = useState<string | undefined>();
  const [treeOpen, setTreeOpen] = useState(true);
  /** The side bar shows the file tree or the Git panel. */
  const [side, setSide] = useState<'files' | 'git'>('files');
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

  useEffect(() => {
    if (typeof ResizeObserver === 'undefined') return;
    const watch = new ResizeObserver(([entry]) => setPaneWidth(entry.contentRect.width));
    watch.observe(pane.current!);
    return () => watch.disconnect();
  }, []);

  // The pane became narrow (the split line was dragged, a phone was turned): the tree would now cover the open file.
  useEffect(() => { setTreeOpen(!narrow || !activeRef.current); }, [narrow]);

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
    if (narrowRef.current && active) setTreeOpen(false);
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
    if (narrowRef.current) setTreeOpen(false);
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
      const changed = new Map<string, boolean>();
      for (const item of events) {
        if (item.kind === 'change' || item.kind === 'add') changed.set(item.path, false);
        if (item.kind === 'unlink') changed.set(item.path, true);
      }
      for (const [target, deleted] of changed) {
        if (tabsRef.current.some((tab) => tab.path === target)) void refreshFromDisk(target, deleted);
      }
    };
    const onRewritten = () => { for (const tab of tabsRef.current) void refreshFromDisk(tab.path, false); };
    const onOpen = (event: Event) => {
      const { path: target, line } = (event as CustomEvent<FilesBusEvents['open-file']>).detail;
      void openFile(target, line);
      void tree.current?.reveal(target);
    };
    const onReveal = (event: Event) => {
      setSide('files');
      setTreeOpen(true);
      void tree.current?.reveal((event as CustomEvent<FilesBusEvents['reveal']>).detail.path);
    };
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
  }, [bus, openFile, refreshFromDisk]);

  useEffect(() => () => editor.current?.destroy(), []);

  // ===== The file tree's side of things =====

  /** Renames or moves, then lets the open tabs follow to the new path. */
  const moveEntry = useCallback(async (from: string, to: string) => {
    const affected = tabsRef.current.filter((tab) => tab.path === from || tab.path.startsWith(`${from}/`));
    if (affected.some((tab) => tab.dirty)) throw new Error(text('saveBeforeMove', { name: baseName(from) }));
    await fileApi.operation(project, { op: 'rename', path: from, to });
    if (!affected.length) return;
    const place = (target: string) => to + target.slice(from.length);
    const current = activeRef.current;
    for (const tab of affected) {
      editor.current?.close(tab.path);
      pendingContent.current.delete(tab.path);
    }
    setTabs((all) => all.map((tab) => (affected.includes(tab) ? { ...tab, path: place(tab.path), kind: 'loading', disk: undefined } : tab)));
    if (current && affected.some((tab) => tab.path === current)) setActive(place(current));
    for (const tab of affected) {
      try {
        applyFile(place(tab.path), await fileApi.read(project, place(tab.path)));
      } catch (failure: any) {
        updateTab(place(tab.path), { kind: 'error', error: failure?.message || String(failure) });
      }
    }
  }, [project, applyFile, updateTab]);

  const dirtyPaths = useMemo(() => new Set(tabs.filter((tab) => tab.dirty).map((tab) => tab.path)), [tabs]);

  /** Drag the line between tree and editor. */
  const startResize = (event: React.PointerEvent) => {
    event.preventDefault();
    (event.currentTarget as HTMLElement).setPointerCapture?.(event.pointerId);
    const left = pane.current!.getBoundingClientRect().left;
    let width = treeWidth;
    const move = (moveEvent: PointerEvent) => {
      width = Math.round(Math.min(Math.max(180, moveEvent.clientX - left), Math.max(180, pane.current!.clientWidth - 240)));
      setTreeWidth(width);
    };
    const up = () => {
      window.removeEventListener('pointermove', move);
      window.removeEventListener('pointerup', up);
      try { localStorage.setItem(TREE_WIDTH_KEY, String(width)); } catch { /* private mode */ }
    };
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', up);
  };

  // ===== Rendering =====

  const current = tabs.find((tab) => tab.path === active);

  return <div ref={pane} className={`fx-pane${narrow ? ' fx-narrow' : ''}${treeOpen ? ' fx-tree-open' : ''}`} style={narrow ? undefined : { gridTemplateColumns: `${treeWidth}px 9px minmax(0, 1fr)` }}>
    {narrow && treeOpen && active && <div className="fx-tree-backdrop" onClick={() => setTreeOpen(false)} />}
    <aside className="fx-tree">
      <div className="fx-toolbar">
        <div className="fx-side-tabs" role="tablist">
          <button role="tab" aria-selected={side === 'files'} className={side === 'files' ? 'fx-side-on' : ''} onClick={() => setSide('files')}>{text('explorer')}</button>
          <button role="tab" aria-selected={side === 'git'} className={side === 'git' ? 'fx-side-on' : ''} onClick={() => setSide('git')}>{text('git')}</button>
        </div>
        <span className="aw-grow" />
        {narrow && active && <button className="fx-tool" aria-label={text('close')} onClick={() => setTreeOpen(false)}><IconX size={14} /></button>}
      </div>
      {/* Kept while Git is shown: what is open and selected in the tree stays. */}
      <div className="fx-side" style={{ display: side === 'files' ? 'flex' : 'none' }}>
        <FileTree ref={tree} project={project} bus={bus} active={active} dirty={dirtyPaths} onOpen={(target) => void openFile(target)} onMoved={moveEntry} onError={setError} onAddToChat={onAddToChat} />
      </div>
      {side === 'git' && <GitPanel project={project} bus={bus} visible onOpenFile={(target) => void openFile(target)} />}
    </aside>
    {!narrow && <div className="fx-divider" role="separator" aria-orientation="vertical" onPointerDown={startResize} />}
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
