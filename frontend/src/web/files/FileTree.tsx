import React, { forwardRef, useCallback, useEffect, useImperativeHandle, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { ApiError } from '../api';
import { useTexts } from '../texts';
import { IconArrowUp, IconChevronDown, IconChevronRight, IconFilePlus, IconFolder, IconMore, IconSearch, IconX } from '../../webview/Icons';
import { fileApi, formatSize, TreeEntry } from './fileApi';
import type { FilesBusEvents } from './FilesPane';
import { useFileIcons } from './icons';
import { NamePrompt } from './NamePrompt';
import { copyName, droppedFiles, SortKey, sortEntries, topmost } from './treeModel';

/**
 * The project's files: a live tree with search, sorting, selection of several items, drag and drop, cut / copy /
 * paste, and deletion that can be undone. Everything a mouse does here is also in the "…" menu (phones) and on the
 * keyboard.
 */

export interface FileTreeHandle { reveal(path: string): Promise<void> }

interface Props {
  project: string;
  bus: EventTarget;
  active?: string;
  dirty: Set<string>;
  onOpen(path: string): void;
  /** A file or folder has a new path; its open tabs follow. */
  onMoved(from: string, to: string): Promise<void>;
  onError(message: string): void;
  onAddToChat(path: string, kind: 'file' | 'folder'): void;
}

interface MenuItem { label: string; hint?: string; danger?: boolean; disabled?: boolean; href?: string; checked?: boolean; run?: () => void }
type Menu = { x: number; y: number; items: Array<MenuItem | null> };

const DRAG_TYPE = 'application/x-arzeno-paths';
const SORT_KEY = 'arzeno.files.sort';
const HIDE_KEY = 'arzeno.files.hideIgnored';
const DETAILS_KEY = 'arzeno.files.details';
const ARCHIVE_NAME = /\.(zip|tgz|tar\.gz|tar)$/i;
const parentOf = (target: string) => (target.includes('/') ? target.slice(0, target.lastIndexOf('/')) : '');
const baseName = (target: string) => target.split('/').pop() || target;
const join = (dir: string, name: string) => (dir ? `${dir}/${name}` : name);
const stored = (key: string) => { try { return localStorage.getItem(key); } catch { return null; } };
const store = (key: string, value: string) => { try { localStorage.setItem(key, value); } catch { /* private mode */ } };

export const FileTree = forwardRef<FileTreeHandle, Props>(function FileTree({ project, bus, active, dirty, onOpen, onMoved, onError, onAddToChat }, ref) {
  const text = useTexts();
  const icon = useFileIcons();
  const [dirs, setDirs] = useState<Record<string, TreeEntry[]>>({});
  const [expanded, setExpanded] = useState<Set<string>>(new Set(['']));
  const [selection, setSelection] = useState<Set<string>>(new Set());
  const [focused, setFocused] = useState<string | undefined>();
  const [sort, setSort] = useState<SortKey>(() => (stored(SORT_KEY) as SortKey) || 'name');
  const [hideIgnored, setHideIgnored] = useState(() => stored(HIDE_KEY) === '1');
  const [details, setDetails] = useState(() => stored(DETAILS_KEY) === '1');
  const [query, setQuery] = useState('');
  const [found, setFound] = useState<{ entries: TreeEntry[]; truncated: boolean } | undefined>();
  const [clipboard, setClipboard] = useState<{ cut: boolean; paths: string[] } | undefined>();
  const [menu, setMenu] = useState<Menu | undefined>();
  const [prompt, setPrompt] = useState<{ title: string; initial: string; nested?: boolean; submit: (value: string) => Promise<void> } | undefined>();
  const [progress, setProgress] = useState('');
  const [undo, setUndo] = useState<Array<{ path: string; trash: string }> | undefined>();
  const [dropDir, setDropDir] = useState<string | undefined>();
  const list = useRef<HTMLDivElement>(null);
  const uploadInput = useRef<HTMLInputElement>(null);
  const folderInput = useRef<HTMLInputElement>(null);
  const uploadDir = useRef('');
  const undoTimer = useRef<number | undefined>();
  const dirsRef = useRef(dirs);
  dirsRef.current = dirs;

  // ===== Loading =====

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
        onError(failure?.message || String(failure));
      }
    }
  }, [project, onError]);

  useEffect(() => { void loadDir(''); }, [loadDir]);

  useEffect(() => {
    const onFs = (event: Event) => {
      const events = (event as CustomEvent<FilesBusEvents['fs-events']>).detail;
      for (const dir of new Set(events.map((item) => parentOf(item.path)))) if (dirsRef.current[dir]) void loadDir(dir);
    };
    bus.addEventListener('fs-events', onFs);
    return () => bus.removeEventListener('fs-events', onFs);
  }, [bus, loadDir]);

  // The search waits for a pause in the typing; an answer to an older question is dropped.
  useEffect(() => {
    if (!query.trim()) return setFound(undefined);
    let live = true;
    const timer = window.setTimeout(() => {
      fileApi.find(project, query).then((result) => { if (live) setFound(result); }, (failure) => { if (live) onError(failure?.message || String(failure)); });
    }, 180);
    return () => { live = false; window.clearTimeout(timer); };
  }, [project, query, onError]);

  const refresh = () => { for (const dir of Object.keys(dirs)) void loadDir(dir); };

  // ===== What is on screen, from top to bottom =====

  const rows = useMemo(() => {
    const result: Array<{ entry?: TreeEntry; depth: number; key: string }> = [];
    if (found) return sortEntries(found.entries, sort, false).map((entry) => ({ entry, depth: 0, key: entry.path }));
    const walk = (dir: string, depth: number) => {
      const entries = dirs[dir];
      if (!entries) return void result.push({ depth, key: `${dir}/…` });
      for (const entry of sortEntries(entries, sort, hideIgnored)) {
        result.push({ entry, depth, key: entry.path });
        if (entry.dir && expanded.has(entry.path)) walk(entry.path, depth + 1);
      }
    };
    walk('', 0);
    return result;
  }, [dirs, expanded, found, sort, hideIgnored]);
  const visible = useMemo(() => rows.flatMap((row) => (row.entry ? [row.entry] : [])), [rows]);
  const byPath = useMemo(() => new Map([...Object.values(dirs).flat(), ...(found?.entries || [])].map((entry) => [entry.path, entry])), [dirs, found]);

  const select = (target: string | undefined, paths: Iterable<string> = target ? [target] : []) => {
    setFocused(target);
    setSelection(new Set(paths));
  };

  const setOpen = (dir: string, open: boolean) => {
    setExpanded((current) => {
      const next = new Set(current);
      if (open) next.add(dir);
      else next.delete(dir);
      return next;
    });
    if (open && !dirsRef.current[dir]) void loadDir(dir);
  };

  const showIn = async (dir: string, target?: string) => {
    const chain = dir ? dir.split('/').map((_, index, parts) => parts.slice(0, index + 1).join('/')) : [];
    setExpanded((current) => new Set([...current, '', ...chain]));
    await Promise.all(['', ...chain].map(loadDir));
    if (target) {
      select(target);
      window.requestAnimationFrame(() => scrollTo(target));
    }
  };
  const scrollTo = (target: string) => list.current?.querySelector(`[data-path="${CSS.escape(target)}"]`)?.scrollIntoView({ block: 'nearest' });

  useImperativeHandle(ref, () => ({
    reveal: async (target) => {
      setQuery('');
      await showIn(parentOf(target), target);
    }
  }));

  const activate = (entry: TreeEntry) => {
    if (!entry.dir) return onOpen(entry.path);
    if (found) {
      setQuery('');
      void showIn(entry.path, entry.path);
    } else {
      setOpen(entry.path, !expanded.has(entry.path));
    }
  };

  const clickRow = (event: React.MouseEvent, entry: TreeEntry) => {
    if (event.shiftKey && focused) {
      const paths = visible.map((item) => item.path);
      const [from, to] = [paths.indexOf(focused), paths.indexOf(entry.path)].sort((a, b) => a - b);
      if (from >= 0) return setSelection(new Set(paths.slice(from, to + 1)));
    }
    if (event.ctrlKey || event.metaKey) {
      const next = new Set(selection);
      if (!next.delete(entry.path)) next.add(entry.path);
      return select(entry.path, next);
    }
    select(entry.path);
    activate(entry);
  };

  // ===== Operations =====

  const run = async (work: () => Promise<unknown>) => {
    onError('');
    try {
      await work();
    } catch (failure: any) {
      onError(failure?.message || String(failure));
    } finally {
      setProgress('');
    }
  };

  /** The folder new things go to: the one that is focused, or the one the focused file is in. */
  const targetDir = () => (focused ? (byPath.get(focused)?.dir ? focused : parentOf(focused)) : '');

  const newEntry = (kind: 'create-file' | 'mkdir', dir: string) => setPrompt({
    title: `${text(kind === 'mkdir' ? 'newFolder' : 'newFile')}${dir ? ` · ${dir}/` : ''}`,
    initial: '',
    nested: true,
    submit: async (name) => {
      const target = join(dir, name);
      await fileApi.operation(project, { op: kind, path: target });
      setQuery('');
      await showIn(parentOf(target), target);
      if (kind === 'create-file') onOpen(target);
    }
  });

  const rename = (entry: TreeEntry) => setPrompt({
    title: text('rename'),
    initial: entry.name,
    submit: async (name) => {
      const target = join(parentOf(entry.path), name);
      if (target === entry.path) return;
      await onMoved(entry.path, target);
      await showIn(parentOf(target), target);
    }
  });

  const nameTaken = async (dir: string) => new Set((await fileApi.tree(project, dir)).map((entry) => entry.name.toLowerCase()));

  /** Moves or copies into a folder; a copy never replaces anything, it gets a name of its own. */
  const transfer = (paths: string[], dir: string, cut: boolean) => run(async () => {
    const sources = topmost(paths).filter((item) => !cut || parentOf(item) !== dir);
    const last: string[] = [];
    for (const [index, source] of sources.entries()) {
      if (sources.length > 1 || !cut) setProgress(text(cut ? 'movingFiles' : 'copyingFiles', { index: index + 1, count: sources.length }));
      if (cut) {
        const target = join(dir, baseName(source));
        await onMoved(source, target);
        last.push(target);
      } else {
        const target = join(dir, copyName(baseName(source), await nameTaken(dir)));
        await fileApi.operation(project, { op: 'copy', path: source, to: target });
        last.push(target);
      }
    }
    if (cut) await Promise.all([...new Set(sources.map(parentOf))].map(loadDir));
    if (!last.length) return;
    await showIn(dir, last[0]);
    setSelection(new Set(last));
  });

  const paste = (dir: string) => {
    if (!clipboard) return;
    if (clipboard.cut) setClipboard(undefined);
    void transfer(clipboard.paths, dir, clipboard.cut);
  };

  const remove = (paths: string[]) => {
    const targets = topmost(paths);
    if (!targets.length) return;
    if (targets.length > 1 && !window.confirm(text('moveManyToTrash', { count: targets.length }))) return;
    if (targets.length === 1 && byPath.get(targets[0])?.dir && !window.confirm(text('moveToTrash', { name: baseName(targets[0]) }))) return;
    void run(async () => {
      const trashed: Array<{ path: string; trash: string }> = [];
      try {
        for (const target of targets) trashed.push({ path: target, trash: (await fileApi.operation(project, { op: 'delete', path: target })).trash! });
      } finally {
        if (trashed.length) {
          setUndo(trashed);
          window.clearTimeout(undoTimer.current);
          undoTimer.current = window.setTimeout(() => setUndo(undefined), 15_000);
        }
        select(undefined);
        await Promise.all([...new Set(targets.map(parentOf))].map(loadDir));
        if (query) setQuery((value) => `${value.trimEnd()} `);
      }
    });
  };

  const undoRemove = () => {
    const items = undo || [];
    setUndo(undefined);
    void run(async () => {
      for (const item of [...items].reverse()) await fileApi.operation(project, { op: 'restore', ...item });
      for (const item of items) await showIn(parentOf(item.path), item.path);
      setSelection(new Set(items.map((item) => item.path)));
    });
  };

  const extract = (entry: TreeEntry) => void run(async () => {
    setProgress(text('extracting', { name: entry.name }));
    const result = await fileApi.operation(project, { op: 'extract', path: entry.path });
    await showIn(result.folder!, result.folder);
  });

  const upload = (files: Array<{ file: File; dir: string }>, dir: string) => run(async () => {
    let replaceAll: boolean | undefined;
    const failed: string[] = [];
    for (const [index, item] of files.entries()) {
      setProgress(text('uploadingFiles', { index: index + 1, count: files.length, name: item.file.name }));
      const folder = join(dir, item.dir).replace(/\/$/, '');
      try {
        await fileApi.upload(project, folder, item.file);
      } catch (failure: any) {
        if (failure instanceof ApiError && failure.status === 409) {
          const replace = replaceAll ?? window.confirm(text('replaceExisting', { name: item.file.name }));
          if (files.length > 1 && replaceAll === undefined) replaceAll = window.confirm(text(replace ? 'replaceRest' : 'keepRest')) ? replace : undefined;
          if (!replace) continue;
          try { await fileApi.upload(project, folder, item.file, true); } catch (second: any) { failed.push(`${item.file.name}: ${second?.message || second}`); }
        } else {
          failed.push(`${item.file.name}: ${failure?.message || failure}`);
        }
      }
    }
    await showIn(dir);
    if (failed.length) throw new Error(`${text('uploadFailed', { count: failed.length })} ${failed.slice(0, 3).join(' · ')}`);
  });

  const pickUpload = (dir: string, folder: boolean) => {
    uploadDir.current = dir;
    (folder ? folderInput : uploadInput).current?.click();
  };

  // ===== Menus =====

  const archiveUrl = (dir: string) => `/api/projects/${encodeURIComponent(project)}/archive${dir ? `?path=${encodeURIComponent(dir)}` : ''}`;
  const copyText = (value: string) => { void navigator.clipboard?.writeText(value).catch(() => undefined); };

  const itemsFor = (entry: TreeEntry): Array<MenuItem | null> => {
    const paths = selection.has(entry.path) && selection.size > 1 ? [...selection] : [entry.path];
    const many = paths.length > 1;
    const dir = entry.dir ? entry.path : parentOf(entry.path);
    return [
      ...(many ? [] : [
        ...(entry.dir ? [
          { label: text('newFile'), run: () => newEntry('create-file', entry.path) },
          { label: text('newFolder'), run: () => newEntry('mkdir', entry.path) },
          { label: text('uploadHere'), run: () => pickUpload(entry.path, false) }
        ] : [{ label: text('open'), hint: 'Enter', run: () => onOpen(entry.path) }]),
        { label: text('addToChat'), run: () => onAddToChat(entry.path, entry.dir ? 'folder' : 'file') },
        null
      ]),
      { label: text('cut'), hint: 'Ctrl+X', run: () => setClipboard({ cut: true, paths }) },
      { label: text('copy'), hint: 'Ctrl+C', run: () => setClipboard({ cut: false, paths }) },
      { label: text('paste'), hint: 'Ctrl+V', disabled: !clipboard, run: () => paste(dir) },
      { label: text('duplicate'), run: () => void transfer(paths, parentOf(entry.path), false) },
      null,
      ...(many ? [] : [
        { label: text('rename'), hint: 'F2', run: () => rename(entry) },
        ...(navigator.clipboard ? [{ label: text('copyPath'), run: () => copyText(entry.path) }] : []),
        ...(ARCHIVE_NAME.test(entry.name) && !entry.dir ? [{ label: text('extract'), run: () => extract(entry) }] : []),
        { label: text(entry.dir ? 'downloadZip' : 'download'), href: entry.dir ? archiveUrl(entry.path) : fileApi.rawUrl(project, entry.path, true) },
        null
      ]),
      { label: many ? text('deleteMany', { count: paths.length }) : text('delete'), hint: 'Del', danger: true, run: () => remove(paths) }
    ];
  };

  const viewItems = (): Array<MenuItem | null> => {
    const toggle = (key: string, value: boolean, set: (value: boolean) => void) => () => { set(!value); store(key, value ? '0' : '1'); };
    return [
      { label: text('upload'), run: () => pickUpload(targetDir(), false) },
      { label: text('uploadFolder'), run: () => pickUpload(targetDir(), true) },
      { label: text('downloadZip'), href: archiveUrl('') },
      { label: text('paste'), hint: 'Ctrl+V', disabled: !clipboard, run: () => paste('') },
      null,
      ...(['name', 'modified', 'size', 'type'] as SortKey[]).map((key) => ({ label: text(key === 'name' ? 'sortName' : key === 'modified' ? 'sortModified' : key === 'size' ? 'sortSize' : 'sortType'), checked: sort === key, run: () => { setSort(key); store(SORT_KEY, key); } })),
      null,
      { label: text('showDetails'), checked: details, run: toggle(DETAILS_KEY, details, setDetails) },
      { label: text('hideIgnored'), checked: hideIgnored, run: toggle(HIDE_KEY, hideIgnored, setHideIgnored) },
      { label: text('collapseAll'), run: () => setExpanded(new Set([''])) },
      { label: text('refresh'), run: refresh }
    ];
  };

  const openMenu = (event: React.MouseEvent, items: Array<MenuItem | null>, under = false) => {
    event.preventDefault();
    event.stopPropagation();
    const box = event.currentTarget.getBoundingClientRect();
    setMenu(under ? { x: box.right - 230, y: box.bottom + 2, items } : { x: event.clientX, y: event.clientY, items });
  };
  const rowMenu = (event: React.MouseEvent, entry: TreeEntry, under = false) => {
    if (!selection.has(entry.path)) select(entry.path);
    openMenu(event, itemsFor(entry), under);
  };

  // ===== Keyboard =====

  const onKeyDown = (event: React.KeyboardEvent) => {
    if ((event.target as HTMLElement).tagName === 'INPUT') return;
    const index = visible.findIndex((entry) => entry.path === focused);
    const entry = visible[index];
    const command = event.ctrlKey || event.metaKey;
    const chosen = selection.size ? [...selection] : entry ? [entry.path] : [];
    const go = (target?: TreeEntry) => {
      if (!target) return;
      if (event.shiftKey) select(target.path, new Set([...selection, target.path]));
      else select(target.path);
      window.requestAnimationFrame(() => scrollTo(target.path));
    };
    const actions: Record<string, (() => void) | undefined> = {
      ArrowDown: () => go(visible[Math.min(index + 1, visible.length - 1)]),
      ArrowUp: () => go(visible[Math.max(index - 1, 0)]),
      Home: () => go(visible[0]),
      End: () => go(visible[visible.length - 1]),
      ArrowRight: entry?.dir ? () => (expanded.has(entry.path) ? go(visible[index + 1]) : setOpen(entry.path, true)) : undefined,
      ArrowLeft: entry ? () => (entry.dir && expanded.has(entry.path) ? setOpen(entry.path, false) : go(byPath.get(parentOf(entry.path)))) : undefined,
      Enter: entry ? () => activate(entry) : undefined,
      F2: entry ? () => rename(entry) : undefined,
      Delete: chosen.length ? () => remove(chosen) : undefined,
      Escape: () => { setClipboard(undefined); if (query) setQuery(''); else select(focused); }
    };
    const commands: Record<string, (() => void) | undefined> = {
      a: () => setSelection(new Set(visible.map((item) => item.path))),
      c: chosen.length ? () => setClipboard({ cut: false, paths: chosen }) : undefined,
      x: chosen.length ? () => setClipboard({ cut: true, paths: chosen }) : undefined,
      v: clipboard ? () => paste(targetDir()) : undefined
    };
    const action = command ? commands[event.key.toLowerCase()] : actions[event.key];
    if (!action) return;
    event.preventDefault();
    event.stopPropagation();
    action();
  };

  // ===== Drag and drop: inside the tree moves (Ctrl copies), from the computer uploads =====

  const canDrop = (event: React.DragEvent) => event.dataTransfer.types.includes(DRAG_TYPE) || event.dataTransfer.types.includes('Files');
  const dropHandlers = (dir: string) => ({
    onDragOver: (event: React.DragEvent) => {
      if (!canDrop(event)) return;
      event.preventDefault();
      event.stopPropagation();
      event.dataTransfer.dropEffect = event.dataTransfer.types.includes(DRAG_TYPE) && !event.ctrlKey && !event.altKey ? 'move' : 'copy';
      if (dropDir !== dir) setDropDir(dir);
    },
    onDrop: (event: React.DragEvent) => {
      setDropDir(undefined);
      if (!canDrop(event)) return;
      event.preventDefault();
      event.stopPropagation();
      const inner = event.dataTransfer.getData(DRAG_TYPE);
      if (inner) {
        let paths: string[] = [];
        try { paths = JSON.parse(inner); } catch { /* not ours */ }
        if (paths.length) void transfer(paths, dir, !event.ctrlKey && !event.altKey);
        return;
      }
      void droppedFiles(event.dataTransfer).then((files) => { if (files.length) void upload(files, dir); });
    }
  });

  // ===== Rendering =====

  const detail = (entry: TreeEntry) => [entry.dir ? '' : formatSize(entry.size), entry.mtime ? new Date(entry.mtime).toLocaleString() : ''].filter(Boolean).join(' · ');
  const cutPaths = clipboard?.cut ? new Set(clipboard.paths) : undefined;

  return <div className="fx-explorer" onKeyDown={onKeyDown}>
    <div className="fx-search">
      <IconSearch size={13} />
      <input value={query} onChange={(event) => setQuery(event.target.value)} placeholder={text('findFiles')} aria-label={text('findFiles')} spellCheck={false}
        onKeyDown={(event) => {
          if (event.key === 'Escape') setQuery('');
          if (event.key === 'Enter' && found && visible[0]) { select(visible[0].path); activate(visible[0]); }
          if (event.key === 'ArrowDown' && visible[0]) { event.preventDefault(); select(visible[0].path); list.current?.focus(); }
        }} />
      {query && <button className="fx-tool" title={text('close')} aria-label={text('close')} onClick={() => setQuery('')}><IconX size={12} /></button>}
      <button className="fx-tool" title={text('newFile')} aria-label={text('newFile')} onClick={() => newEntry('create-file', targetDir())}><IconFilePlus size={15} /></button>
      <button className="fx-tool" title={text('newFolder')} aria-label={text('newFolder')} onClick={() => newEntry('mkdir', targetDir())}><IconFolder size={15} /></button>
      <button className="fx-tool" title={text('upload')} aria-label={text('upload')} onClick={() => pickUpload(targetDir(), false)}><IconArrowUp size={15} /></button>
      <button className="fx-tool" title={text('moreActions')} aria-label={text('moreActions')} aria-haspopup="menu" onClick={(event) => openMenu(event, viewItems(), true)}><IconMore size={15} /></button>
      <input ref={uploadInput} type="file" multiple hidden onChange={(event) => { const files = Array.from(event.target.files || []).map((file) => ({ file, dir: '' })); event.target.value = ''; if (files.length) void upload(files, uploadDir.current); }} />
      <input ref={folderInput} type="file" multiple hidden {...{ webkitdirectory: '' }} onChange={(event) => { const files = Array.from(event.target.files || []).map((file) => ({ file, dir: parentOf(file.webkitRelativePath) })); event.target.value = ''; if (files.length) void upload(files, uploadDir.current); }} />
    </div>
    <div ref={list} className={`fx-list${dropDir === '' ? ' fx-drop' : ''}`} role="tree" aria-label={text('explorer')} aria-multiselectable tabIndex={0}
      onClick={(event) => { if (event.target === event.currentTarget) select(undefined); }}
      onContextMenu={(event) => { if (event.target === event.currentTarget) openMenu(event, viewItems()); }}
      onDragLeave={(event) => { if (!event.currentTarget.contains(event.relatedTarget as Node)) setDropDir(undefined); }}
      {...dropHandlers('')}>
      {rows.map(({ entry, depth, key }) => {
        if (!entry) return <div key={key} className="fx-row fx-muted" style={{ paddingLeft: 12 + depth * 14 }}>{text('loading')}</div>;
        const open = !found && expanded.has(entry.path);
        const dir = entry.dir ? entry.path : parentOf(entry.path);
        return <div key={key} data-path={entry.path} role="treeitem" aria-level={depth + 1} aria-selected={selection.has(entry.path)} aria-expanded={entry.dir ? open : undefined}
          className={`fx-row${selection.has(entry.path) ? ' fx-selected' : ''}${focused === entry.path ? ' fx-focused' : ''}${active === entry.path ? ' fx-open' : ''}${entry.ignored ? ' fx-ignored' : ''}${cutPaths?.has(entry.path) ? ' fx-cut' : ''}${entry.dir && dropDir === entry.path ? ' fx-drop' : ''}`}
          style={{ paddingLeft: 8 + depth * 14 }}
          title={`${entry.path}\n${detail(entry)}`}
          draggable
          onDragStart={(event) => {
            const paths = selection.has(entry.path) ? [...selection] : [entry.path];
            event.dataTransfer.setData(DRAG_TYPE, JSON.stringify(paths));
            event.dataTransfer.effectAllowed = 'copyMove';
          }}
          onDragEnd={() => setDropDir(undefined)}
          onClick={(event) => clickRow(event, entry)}
          onContextMenu={(event) => rowMenu(event, entry)}
          {...dropHandlers(dir)}
        >
          <span className="fx-twisty">{entry.dir && !found ? (open ? <IconChevronDown size={12} /> : <IconChevronRight size={12} />) : null}</span>
          {icon && <img className="fx-icon" src={icon(entry.name, entry.dir ? (open ? 'folder-open' : 'folder') : 'file')} alt="" draggable={false} />}
          <span className="fx-name">{entry.name}{entry.link ? ' ↗' : ''}{found && parentOf(entry.path) && <small>{parentOf(entry.path)}</small>}</span>
          {dirty.has(entry.path) && <span className="fx-dot" title={text('modified')} />}
          {details && !entry.dir && <span className="fx-size">{formatSize(entry.size)}</span>}
          <button className="fx-more" title={text('moreActions')} aria-label={text('moreActions')} aria-haspopup="menu" tabIndex={-1} onClick={(event) => rowMenu(event, entry, true)}><IconMore size={14} /></button>
        </div>;
      })}
      {found && visible.length === 0 && <div className="fx-row fx-muted">{text('noFilesFound')}</div>}
      {found?.truncated && <div className="fx-row fx-muted">{text('moreFilesFound')}</div>}
      {!found && dirs['']?.length === 0 && <div className="fx-start aw-muted">{text('emptyProjectHint')}</div>}
    </div>
    {selection.size > 1 && <div className="fx-foot"><span className="aw-grow">{text('selectedFiles', { count: selection.size })}</span>
      <button className="btn btn-small btn-quiet" onClick={() => setClipboard({ cut: true, paths: [...selection] })}>{text('cut')}</button>
      <button className="btn btn-small btn-quiet" onClick={() => setClipboard({ cut: false, paths: [...selection] })}>{text('copy')}</button>
      <button className="btn btn-small btn-quiet" onClick={() => remove([...selection])}>{text('delete')}</button></div>}
    {clipboard && <div className="fx-foot"><span className="aw-grow">{text(clipboard.cut ? 'clipboardCut' : 'clipboardCopy', { count: clipboard.paths.length })}</span>
      <button className="btn btn-small" title={targetDir() || '/'} onClick={() => paste(targetDir())}>{text('paste')}</button>
      <button className="fx-tool" aria-label={text('cancel')} title={text('cancel')} onClick={() => setClipboard(undefined)}><IconX size={12} /></button></div>}
    {undo && <div className="fx-foot" role="status"><span className="aw-grow">{undo.length === 1 ? text('trashedOne', { name: baseName(undo[0].path) }) : text('trashedMany', { count: undo.length })}</span>
      <button className="btn btn-small" onClick={undoRemove}>{text('undo')}</button></div>}
    {progress && <div className="fx-foot" role="status"><span className="fx-spinner" />{progress}</div>}
    {/* In the page itself: in the narrow layout the tree is a layer of its own, which would cut these off. */}
    {menu && createPortal(<ContextMenu menu={menu} onClose={() => { setMenu(undefined); list.current?.focus({ preventScroll: true }); }} />, document.body)}
    {prompt && createPortal(<NamePrompt {...prompt} onClose={() => setPrompt(undefined)} />, document.body)}
  </div>;
});

function ContextMenu({ menu, onClose }: { menu: Menu; onClose: () => void }) {
  const box = useRef<HTMLDivElement>(null);
  const [place, setPlace] = useState({ left: menu.x, top: menu.y });
  useEffect(() => {
    const size = box.current!.getBoundingClientRect();
    setPlace({ left: Math.max(6, Math.min(menu.x, window.innerWidth - size.width - 6)), top: Math.max(6, Math.min(menu.y, window.innerHeight - size.height - 6)) });
    box.current!.querySelector<HTMLElement>('[role="menuitem"]:not(:disabled)')?.focus();
  }, [menu]);
  const onKeyDown = (event: React.KeyboardEvent) => {
    event.stopPropagation();
    if (event.key === 'Escape') return onClose();
    if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
    event.preventDefault();
    const items = Array.from(box.current!.querySelectorAll<HTMLElement>('[role="menuitem"]:not(:disabled)'));
    const next = items.indexOf(document.activeElement as HTMLElement) + (event.key === 'ArrowDown' ? 1 : -1);
    items[(next + items.length) % items.length]?.focus();
  };
  const content = (item: MenuItem) => <><span className="aw-grow">{item.label}</span>{item.checked ? <kbd>✓</kbd> : item.hint ? <kbd>{item.hint}</kbd> : null}</>;
  return <div className="fx-menu-backdrop" onClick={onClose} onContextMenu={(event) => { event.preventDefault(); onClose(); }} onKeyDown={onKeyDown}>
    <div ref={box} className="aw-menu fx-menu" role="menu" style={place} onClick={(event) => event.stopPropagation()}>
      {menu.items.map((item, index) => item === null
        ? <hr key={index} />
        : item.href
          ? <a key={index} role="menuitem" href={item.href} download onClick={onClose}>{content(item)}</a>
          : <button key={index} role="menuitem" className={item.danger ? 'fx-danger' : ''} disabled={item.disabled} onClick={() => { onClose(); item.run?.(); }}>{content(item)}</button>)}
    </div>
  </div>;
}
