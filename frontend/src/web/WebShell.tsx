import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { App } from '../webview/App';
import type { ServerToUi } from '../server/protocol';
import type { FileChange } from '../types';
import { api } from './api';
import { ChangePasswordDialog } from './AuthPages';
import { Bridge, ConnectionState } from './bridge';
import { DiffDialog, HostDialogView, PendingDialog } from './HostDialogs';
import { BrowserView } from './BrowserView';
import { ShellView } from './ShellView';
import { emit, FilesPane } from './files/FilesPane';
import { NewProjectDialog } from './ProjectsPage';
import { useTexts } from './texts';
import { desktopUpdate } from './desktopUpdate';

type ListDirResult = Extract<ServerToUi, { type: 'list-dir-result' }>;
export type View = 'chat' | 'files' | 'browser' | 'shell' | 'split';
/** What "Both" shows beside the chat: the files and editor, or the agent's browser. */
type Side = 'files' | 'browser' | 'shell';

const VIEW_KEY = 'arzeno-web-view';
const SIDE_KEY = 'arzeno-web-side';
/** Neither half of the split view gets narrower than this. */
const MIN_HALF = 320;
const CHAT_WIDTH_KEY = 'arzeno-web-chat-width';
/** Below this width the editor and the chat do not fit side by side. */
const SPLIT_MIN_WIDTH = 900;

function stored<T>(key: string, fallback: T): T {
  try {
    const value = localStorage.getItem(key);
    return value ? JSON.parse(value) as T : fallback;
  } catch {
    return fallback;
  }
}

function store(key: string, value: unknown): void {
  try { localStorage.setItem(key, JSON.stringify(value)); } catch { /* private mode */ }
}

async function signOut(everywhere: boolean): Promise<void> {
  try { await api('POST', everywhere ? '/api/auth/logout-all' : '/api/auth/logout', {}); } catch { /* already signed out */ }
  location.href = '/';
}

/** The bar above every signed-in page: product, project, connection, project list and account menu. */
export function TopBar({ project, connection, username, view, onView, canSplit }: { project?: string; connection?: ConnectionState; username?: string; view?: View; onView?: (view: View) => void; canSplit?: boolean }) {
  const text = useTexts();
  const [menu, setMenu] = useState(false);
  const [password, setPassword] = useState(false);
  const insecure = location.protocol !== 'https:' && !/^(localhost|127\.0\.0\.1|\[::1\])$/.test(location.hostname);
  return <>
    <header className="aw-topbar">
      <a className="aw-brand" href="/">Arzeno</a><span className="aw-rust-badge" title="Rust server">Rust</span>
      {project && <span className="aw-project-title" title={project}>{project}</span>}
      {connection && connection !== 'open' && connection !== 'failed' && <span className="aw-status">{text(connection === 'connecting' ? 'connecting' : 'reconnecting')}</span>}
      <span className="aw-grow" />
      {view && onView && <div className="aw-views" role="tablist">
        {(['chat', 'files', 'browser', 'shell', ...(canSplit ? ['split'] : [])] as View[]).map((item) => <button key={item} role="tab" aria-selected={view === item} className={view === item ? 'aw-view-on' : ''} onClick={() => onView(item)}>
          {text(item === 'chat' ? 'viewChat' : item === 'files' ? 'viewFiles' : item === 'browser' ? 'viewBrowser' : item === 'shell' ? 'viewShell' : 'viewBoth')}
        </button>)}
      </div>}
      {project && <a className="btn btn-small btn-quiet aw-projects-link" href="/">{text('projects')}</a>}
      <div className="aw-menu-wrap">
        <button className="btn btn-small btn-quiet" onClick={() => setMenu(!menu)} aria-expanded={menu}><span className="aw-user-name">{username || text('account')}</span> ▾</button>
        {menu && <div className="aw-menu" onMouseLeave={() => setMenu(false)}>
          {project && <a className="aw-menu-projects" href="/">{text('projects')}</a>}
          {project && <button onClick={() => { setMenu(false); window.dispatchEvent(new CustomEvent('arzeno-open-settings')); }}>{text('settings')}</button>}
          <button onClick={() => { setMenu(false); setPassword(true); }}>{text('changePassword')}</button>
          <button onClick={() => void signOut(false)}>{text('signOut')}</button>
          <button onClick={() => void signOut(true)}>{text('signOutEverywhere')}</button>
        </div>}
      </div>
    </header>
    {insecure && <div className="aw-insecure">{text('insecureBanner')}</div>}
    {password && <ChangePasswordDialog onClose={() => setPassword(false)} />}
  </>;
}

/**
 * One project in the browser: the shared chat UI (App, unchanged) talking to the server over the bridge, plus the
 * server's own overlays: in-page dialogs, toasts, the diff window and the new-project dialog.
 */
export function WebShell({ project, username, onSignedOut }: { project: string; username?: string; onSignedOut: () => void }) {
  const text = useTexts();
  const [connection, setConnection] = useState<ConnectionState>('connecting');
  const [connectionError, setConnectionError] = useState<boolean>(false);
  const [dialogs, setDialogs] = useState<PendingDialog[]>([]);
  const [toasts, setToasts] = useState<Array<{ id: number; level: string; message: string }>>([]);
  const [diff, setDiff] = useState<FileChange | undefined>();
  const [newProject, setNewProject] = useState(false);
  const [user, setUser] = useState(username);
  const dirRequests = useRef(new Map<string, (result: ListDirResult) => void>());
  const [width, setWidth] = useState(window.innerWidth);
  const [view, setViewState] = useState<View>(() => stored<View>(VIEW_KEY, 'chat'));
  const [side, setSideState] = useState<Side>(() => stored<Side>(SIDE_KEY, 'files'));
  const [chatWidth, setChatWidth] = useState(() => stored<number>(CHAT_WIDTH_KEY, 520));
  const files = useMemo(() => new EventTarget(), []);
  const canSplit = width >= SPLIT_MIN_WIDTH;
  const shown: View = view === 'split' && !canSplit ? side : view;
  /** The pane left of the chat (or alone): files and editor, or the browser. */
  const pane: Side = shown === 'files' || shown === 'browser' || shown === 'shell' ? shown : side;
  const setSide = (next: Side) => {
    setSideState(next);
    store(SIDE_KEY, next);
  };
  const setView = (next: View) => {
    setViewState(next);
    store(VIEW_KEY, next);
    if (next === 'files' || next === 'browser' || next === 'shell') setSide(next);
  };
  const viewRef = useRef(view);
  viewRef.current = view;
  const canSplitRef = useRef(canSplit);
  canSplitRef.current = canSplit;
  /** Something to look at in a pane: it comes into view (beside the chat when there is room, and it was the chat). */
  const showPane = (target: Side) => {
    setSide(target);
    if (viewRef.current === 'chat') setView(canSplitRef.current ? 'split' : target);
    else if (viewRef.current !== 'split') setView(target);
  };
  const showFiles = () => showPane('files');
  /** The picked element is in the chat now: show the chat (beside the browser when there is room). */
  const showChatAfterPick = useCallback(() => {
    if (viewRef.current === 'split' || viewRef.current === 'chat') return;
    setView(canSplitRef.current ? 'split' : 'chat');
  }, []);

  useEffect(() => {
    const onResize = () => setWidth(window.innerWidth);
    window.addEventListener('resize', onResize);
    return () => window.removeEventListener('resize', onResize);
  }, []);

  /** A message for the shared UI. */
  const toApp = (message: unknown) => window.dispatchEvent(new MessageEvent('message', { data: message }));
  const updates = useMemo(() => desktopUpdate(toApp), []);

  const bridge = useMemo(() => new Bridge(project, {
    onChat: (message) => toApp(updates.fromServer(message)),
    onState: setConnection,
    onSignedOut,
    onFailed: () => setConnectionError(true),
    onServer: (message) => {
      switch (message.type) {
        case 'hello':
          setUser(message.username);
          break;
        case 'host-dialog':
          setDialogs((current) => current.some((item) => item.id === message.id) ? current : [...current, { id: message.id, project: message.project, dialog: message.dialog }]);
          break;
        case 'host-dialog-closed':
          setDialogs((current) => current.filter((item) => item.id !== message.id));
          break;
        case 'toast': {
          const id = Date.now() + Math.random();
          setToasts((current) => [...current.slice(-3), { id, level: message.level, message: message.message }]);
          setTimeout(() => setToasts((current) => current.filter((item) => item.id !== id)), message.level === 'error' ? 12_000 : 6_000);
          break;
        }
        case 'navigate': {
          const query = message.project ? `?project=${encodeURIComponent(message.project)}${message.file ? `&file=${encodeURIComponent(message.file)}${message.line ? `&line=${message.line}` : ''}` : ''}` : '';
          location.href = `/${query}`;
          break;
        }
        case 'fs-events':
          emit(files, 'fs-events', message.events);
          break;
        case 'open-file':
          showFiles();
          emit(files, 'open-file', { path: message.path, line: message.line });
          break;
        case 'reveal':
          showFiles();
          emit(files, 'reveal', { path: message.path });
          break;
        case 'new-project':
          setNewProject(true);
          break;
        case 'show-diff':
          setDiff(message.change);
          break;
        case 'browser-state':
        case 'browser-frame':
          files.dispatchEvent(new CustomEvent('browser', { detail: message }));
          break;
        case 'shell-data':
        case 'shell-exit':
          files.dispatchEvent(new CustomEvent('shell', { detail: message }));
          break;
        case 'list-dir-result':
          dirRequests.current.get(message.requestId)?.(message);
          dirRequests.current.delete(message.requestId);
          break;
      }
    }
  }), [project]);

  useEffect(() => {
    bridge.start();
    bridge.sendChat({ type: 'webview-ready' });
    // ?file=…&line=… (a link from another project's chat): open it once the editor is there.
    const params = new URLSearchParams(location.search);
    const file = params.get('file');
    if (file) {
      showFiles();
      window.setTimeout(() => emit(files, 'open-file', { path: file, line: Number(params.get('line')) || undefined }), 0);
      params.delete('file');
      params.delete('line');
      history.replaceState(null, '', `/?${params.toString()}`);
    }
    return () => bridge.stop();
  }, [bridge]);

  // The settings panel lies over the chat: with only the files (or browser, shell) on screen, bring the chat up first.
  useEffect(() => {
    const onSettings = () => { if (viewRef.current !== 'chat') setView(canSplitRef.current && viewRef.current === 'split' ? 'split' : 'chat'); };
    window.addEventListener('arzeno-open-settings', onSettings);
    return () => window.removeEventListener('arzeno-open-settings', onSettings);
  }, []);

  /** Drag the line between editor and chat to share the width. */
  const clampChat = (value: number) => Math.round(Math.min(Math.max(MIN_HALF, value), window.innerWidth - MIN_HALF));
  const resizeByKey = (event: React.KeyboardEvent) => {
    const step = event.key === 'ArrowLeft' ? 40 : event.key === 'ArrowRight' ? -40 : 0;
    if (!step) return;
    event.preventDefault();
    setChatWidth((value) => { const next = clampChat(value + step); store(CHAT_WIDTH_KEY, next); return next; });
  };
  const evenHalves = () => { const half = clampChat(window.innerWidth / 2); setChatWidth(half); store(CHAT_WIDTH_KEY, half); };
  const startResize = (event: React.PointerEvent) => {
    event.preventDefault();
    // Held by the line itself: over the browser view or a text selection the drag goes on.
    (event.currentTarget as HTMLElement).setPointerCapture?.(event.pointerId);
    const move = (moveEvent: PointerEvent) => setChatWidth(clampChat(window.innerWidth - moveEvent.clientX));
    const up = () => {
      window.removeEventListener('pointermove', move);
      window.removeEventListener('pointerup', up);
      setChatWidth((value) => { store(CHAT_WIDTH_KEY, value); return value; });
    };
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', up);
  };
  const splitChatWidth = Math.max(MIN_HALF, Math.min(chatWidth, width - MIN_HALF));

  const listDir = (folder: string) => new Promise<ListDirResult>((resolve) => {
    const requestId = `${Date.now()}-${Math.random().toString(36).slice(2)}`;
    dirRequests.current.set(requestId, resolve);
    bridge.sendServer({ type: 'list-dir', requestId, path: folder });
  });
  const answer = (id: string, result: unknown) => {
    setDialogs((current) => current.filter((item) => item.id !== id));
    bridge.sendServer({ type: 'host-dialog-answer', id, result });
  };

  return <div className="aw-shell">
    <TopBar project={project} connection={connection} username={user} view={shown} onView={setView} canSplit={canSplit} />
    {connectionError && <div className="aw-connection-error" role="alert">
      <strong>{text('wsFailed')}</strong>
      <p>{text('wsFailedHint')}</p>
      <button className="btn btn-small" onClick={() => { setConnectionError(false); bridge.start(); }}>{text('retry')}</button>
    </div>}
    <div className={`aw-work aw-show-${shown === 'chat' || shown === 'split' ? shown : 'files'}`}>
      <div className="aw-files">
        <div className="aw-pane" style={{ display: pane === 'files' ? 'flex' : 'none' }}>
          <FilesPane project={project} bus={files} onEditorState={(state) => bridge.sendServer({ type: 'editor-state', state })}
            onAddToChat={(path, kind) => { bridge.sendChat({ type: 'attach-workspace-path', path, kind }); if (shown !== 'split') setView('chat'); }} />
        </div>
        <div className="aw-pane" style={{ display: pane === 'browser' ? 'flex' : 'none' }}>
          <BrowserView visible={pane === 'browser' && shown !== 'chat'} bus={files} send={(message) => bridge.sendServer(message)}
            sendChat={(message) => bridge.sendChat(message)} onPicked={showChatAfterPick} />
        </div>
        <div className="aw-pane" style={{ display: pane === 'shell' ? 'flex' : 'none' }}>
          <ShellView visible={pane === 'shell' && shown !== 'chat'} bus={files} send={(message) => bridge.sendServer(message)} />
        </div>
      </div>
      <div className="aw-divider" onPointerDown={startResize} onDoubleClick={evenHalves} onKeyDown={resizeByKey} role="separator" aria-orientation="vertical" tabIndex={0} aria-label={text('resizeHalves')} title={text('resizeHalves')} />
      <div className="aw-app" style={shown === 'split' ? { width: splitChatWidth, flex: '0 0 auto' } : undefined}>
        <App onMessage={(message) => {
          // Opening the browser or picking an element in it: the browser comes into view.
          if (message.type === 'browser-open' || message.type === 'browser-pick') showPane('browser');
          if (!updates.fromApp(message)) bridge.sendChat(message);
        }} layoutWidth={shown === 'split' ? splitChatWidth : undefined} />
      </div>
    </div>
    {dialogs[0] && <HostDialogView key={dialogs[0].id} pending={dialogs[0]} currentProject={project} answer={answer} listDir={listDir} />}
    {diff && <DiffDialog change={diff} onClose={() => setDiff(undefined)} />}
    {newProject && <NewProjectDialog onClose={() => setNewProject(false)} />}
    <div className="aw-toasts" aria-live="polite">
      {toasts.map((toast) => <div key={toast.id} className={`aw-toast aw-toast-${toast.level}`} onClick={() => setToasts((current) => current.filter((item) => item.id !== toast.id))}>{toast.message}</div>)}
    </div>
  </div>;
}
