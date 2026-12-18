import { ExtensionMessage, FileChange } from '../types';

/**
 * Everything the chat controller needs from the application that hosts it. The VS Code extension and the
 * desktop app each implement this once; the controller, the agent and the UI are shared.
 */

/** Key/value state that survives restarts (VS Code globalState, a JSON file on the desktop). */
export interface HostStorage {
  get<T>(key: string): T | undefined;
  get<T>(key: string, defaultValue: T): T;
  update(key: string, value: unknown): Promise<void>;
  /** Encrypted secrets (API keys): VS Code SecretStorage, Electron safeStorage. */
  secrets: {
    get(key: string): Promise<string | undefined>;
    store(key: string, value: string): Promise<void>;
    delete(key: string): Promise<void>;
  };
  /** Folder of an older settings.json to migrate from, if the host had one. */
  legacyStoragePath?: string;
}

export interface PickItem {
  label: string;
  description?: string;
  detail?: string;
}

export interface PickPathsOptions {
  files: boolean;
  folders: boolean;
  many: boolean;
  title: string;
  openLabel?: string;
  filters?: Record<string, string[]>;
}

/** The editor the user is looking at (VS Code only; the desktop app has none). */
export interface ActiveEditorInfo {
  absolutePath: string;
  languageId: string;
  lineCount: number;
  cursorLine: number;
  cursorColumn: number;
  selectionText: string;
  selectionStartLine: number;
  selectionEndLine: number;
  visibleStartLine?: number;
  visibleEndLine?: number;
  /** Text of the document, or of lines [startLine, endLine] (0-based, inclusive). */
  getText(startLine?: number, endLine?: number): string;
}

/** vscode: the extension; desktop: the Electron app; web: the self-hosted server, used from a browser. */
export type HostKind = 'vscode' | 'desktop' | 'web';

export interface HostAdapter {
  readonly kind: HostKind;
  /** Folder the agent works in; undefined when none is open. */
  workspaceRoot(): string | undefined;
  /** Where the audit log of approval decisions is written. Without it: ~/.arzeno/audit/approvals.jsonl. */
  auditLogFile?(): string | undefined;
  /** Who is acting, for the audit log (the signed-in user on the server). Without it the entries carry no name. */
  auditActor?(): string | undefined;
  /** What this host can do about a new version (optional). Without it the About section links to the release page. */
  updateCapability?(): { canInstall: boolean; installHint?: string };
  /** Downloads and installs the new version and restarts the app. Resolves with a message for the user. */
  installUpdate?(): Promise<string>;
  /** Path shown to the user and the model for a file (workspace-relative when inside it). */
  relativePath(absolutePath: string): string;
  /** Ports this app's own server listens on, on the machine where the agent runs: the agent must not use them. */
  reservedPorts?(): number[];

  /** Sends a message to the chat UI (dropped when the UI is not showing). */
  postMessage(message: ExtensionMessage): void;
  /** True while the chat UI is open and can show approval, question and plan cards. */
  isUiVisible(): boolean;

  notify(level: 'info' | 'warning' | 'error', message: string): void;
  /** Modal confirmation; resolves true when the user chose `action`. */
  confirm(message: string, detail: string, action: string): Promise<boolean>;
  pickPaths(options: PickPathsOptions): Promise<string[] | undefined>;
  pickItems<T extends PickItem>(items: T[], options: { title: string; placeHolder?: string; canPickMany?: boolean }): Promise<T[] | undefined>;
  inputText(title: string, prompt: string): Promise<string | undefined>;

  openFile(absolutePath: string, line?: number): Promise<void>;
  /** Opens a folder in the system file manager. */
  revealFolder(absolutePath: string): Promise<void>;
  showDiff(change: FileChange, absolutePath: string): Promise<void>;
  /** Absolute paths of workspace files matching a glob, excluding the given glob. */
  findFiles(include: string, exclude: string, maxResults: number): Promise<string[]>;
  /** Absolute paths of documents open in editors, active first. */
  openDocuments(): string[];
  activeEditor(): ActiveEditorInfo | undefined;
  onActiveEditorChange(listener: () => void): void;

  storage: HostStorage;
  /** Lets the user add a project folder and switch to it (desktop app only). */
  chooseWorkspaceFolder?(): Promise<void>;
  /**
   * Projects open in the app (desktop: the sidebar list; VS Code: the folders of a multi-root workspace). The
   * active one is this controller's workspace; the agent may read the others after the user approves.
   */
  listProjects?(): ProjectInfo[];
  switchProject?(projectPath: string): Promise<void>;
  removeProject?(projectPath: string): Promise<void>;
  /**
   * Shows a conversation of another project (a global search result). The conversation was already stored as that
   * project's active one, so a project that starts now opens on it.
   */
  openProjectConversation?(projectPath: string, workspaceId: string, conversationId: string): Promise<void>;
  /**
   * Deletes a project's saved conversations, including the one on screen, and removes it from the project list.
   * Without it the controller deletes the history itself (VS Code: one project per window).
   */
  deleteProject?(workspaceId: string, projectPath?: string): Promise<void>;
}

export interface ProjectInfo {
  name: string;
  path: string;
  active: boolean;
  /** An agent is running in that project right now. */
  working?: boolean;
}
