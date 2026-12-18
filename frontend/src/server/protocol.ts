import { FileChange } from '../types';
import { PickItem } from '../host/HostAdapter';

/**
 * What travels over the browser's WebSocket. Chat messages (ExtensionMessage / WebviewMessage) go unchanged on the
 * "chat" channel, exactly as between the desktop window and its main process; the "srv" channel carries what only
 * the web host has: in-page dialogs, toasts, navigation and the folder browser.
 */
export type Frame =
  | { ch: 'chat'; msg: any }
  | { ch: 'srv'; msg: ServerToUi | UiToServer };

export type HostDialog =
  | { kind: 'confirm'; message: string; detail: string; action: string }
  | { kind: 'pick-items'; title: string; placeHolder?: string; items: PickItem[]; canPickMany: boolean }
  | { kind: 'input-text'; title: string; prompt: string }
  | { kind: 'pick-paths'; title: string; files: boolean; folders: boolean; many: boolean; openLabel?: string; start: string };

export interface DirEntry { name: string; dir: boolean }

/** What the built-in editor shows, so the agent knows the active file and selection (as in VS Code). */
export interface EditorState {
  /** Project-relative paths of the open tabs, active first. */
  open: string[];
  active?: { path: string; line: number; column: number; selection: string; selectionStartLine: number; selectionEndLine: number; visibleStartLine?: number; visibleEndLine?: number };
}

/** The user's input in the live browser view, in CSS pixels of the page. */
export type BrowserInput =
  | { kind: 'mouse'; type: 'mousePressed' | 'mouseReleased' | 'mouseMoved' | 'mouseWheel'; x: number; y: number; button?: 'none' | 'left' | 'middle' | 'right'; clickCount?: number; deltaX?: number; deltaY?: number; modifiers?: number }
  | { kind: 'key'; type: 'keyDown' | 'keyUp'; key: string; code: string; keyCode: number; modifiers?: number }
  | { kind: 'text'; text: string };

export interface BrowserTabInfo { id: string; title: string; url: string; active: boolean }

export type ServerToUi =
  | { type: 'hello'; project: string; username: string }
  | { type: 'host-dialog'; id: string; project: string; dialog: HostDialog }
  | { type: 'host-dialog-closed'; id: string }
  | { type: 'toast'; level: 'info' | 'warning' | 'error'; message: string }
  | { type: 'navigate'; project?: string; file?: string; line?: number }
  | { type: 'new-project' }
  | { type: 'show-diff'; change: FileChange }
  | { type: 'list-dir-result'; requestId: string; path: string; entries: DirEntry[]; error?: string }
  | { type: 'fs-events'; events: Array<{ kind: 'add' | 'change' | 'unlink' | 'addDir' | 'unlinkDir'; path: string }> }
  | { type: 'open-file'; path: string; line?: number }
  | { type: 'reveal'; path: string }
  | { type: 'browser-state'; open: boolean; starting?: boolean; error?: string; tabs: BrowserTabInfo[] }
  | { type: 'browser-frame'; data: string; width: number; height: number }
  | { type: 'shell-data'; data: string }
  | { type: 'shell-exit'; code: number | null; message?: string };

export type UiToServer =
  | { type: 'host-dialog-answer'; id: string; result: unknown }
  | { type: 'list-dir'; requestId: string; path: string }
  | { type: 'editor-state'; state: EditorState }
  | { type: 'browser-watch'; on: boolean }
  | { type: 'browser-input'; event: BrowserInput }
  | { type: 'browser-nav'; action: 'go' | 'back' | 'forward' | 'reload' | 'new-tab'; url?: string }
  | { type: 'browser-tab'; id: string }
  | { type: 'browser-viewport'; mode: 'desktop' | 'phone' }
  | { type: 'shell-open' }
  | { type: 'shell-input'; data: string }
  | { type: 'shell-interrupt' }
  | { type: 'shell-close' };
