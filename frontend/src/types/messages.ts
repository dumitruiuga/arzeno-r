import { FileChange, GenerationMetrics, PromptAttachment, ToolCallProgress, WorkspaceFileEntry } from './chat';
import { AppSettings, ChatMode, ProviderConfig, ProviderModel, ReasoningMode } from './settings';

export type StoreItemKind = 'skill' | 'agent';
export interface StoreItem {
  id: string;
  kind: StoreItemKind;
  name: string;
  description: string;
  fileName: string;
  content: string;
  source: 'local' | 'skills.sh';
  installs?: number;
  installed?: boolean;
  updateAvailable?: boolean;
}

/** A skill or agent installed in the user (~/.arzeno) or project (.arzeno) folders. */
export interface InstalledItem {
  kind: 'skill' | 'agent';
  scope: 'user' | 'project';
  name: string;
  description: string;
  path: string;
}

export interface ConversationMessage {
  role: 'user' | 'agent' | 'thinking';
  content: string;
  references?: PromptAttachment[];
  metrics?: GenerationMetrics;
}

export interface Conversation {
  id: string;
  title: string;
  messages: ConversationMessage[];
  updatedAt: number;
  draftContent?: string;
  draftAttachments?: PromptAttachment[];
  activity?: Array<{ tool: string; content: string }>;
  events?: ConversationEvent[];
  /** The next-prompt suggestions, kept for a page that reloads. They hold while `after` is still the last message. */
  suggestions?: { after: string; items: string[] };
}

export type ConversationEvent =
  | { type: 'message'; role: ConversationMessage['role']; content: string; streaming?: boolean; guidance?: boolean; references?: PromptAttachment[]; metrics?: GenerationMetrics }
  | { type: 'tool'; tool: string; content: string }
  | { type: 'file-change'; change: FileChange; decision?: 'kept' | 'skipped' | 'undone' };

/** What the About section shows: the running version, the newest release and what this host can do about it. */
export interface UpdateInfo {
  current: string;
  latest?: { version: string; name: string; url: string; publishedAt?: string; notes: string; prerelease: boolean };
  available: boolean;
  checkedAt?: number;
  checking?: boolean;
  error?: string;
  /** This host can download and install the new version itself (the desktop app on Windows and Linux AppImage). */
  canInstall: boolean;
  /** Why it cannot, or what to do instead (shown under the buttons). */
  installHint?: string;
  installing?: boolean;
  installMessage?: string;
  /** The page with every release and its notes. */
  releasesUrl?: string;
}

export type ExtensionMessage =
  | { type: 'agent-message'; role: 'user' | 'agent' | 'thinking'; content: string; streaming?: boolean; metrics?: GenerationMetrics }
  | { type: 'generation-metrics'; metrics: GenerationMetrics }
  | { type: 'tool-progress'; progress?: ToolCallProgress }
  | { type: 'goal'; goal?: string }
  | { type: 'agent-status'; status: AgentStatus }
  | { type: 'tool-log'; tool: string; content: string }
  | { type: 'approval-request'; id: string; fileName: string; oldContent: string; newContent: string; toolName?: string; description?: string; hasPreview?: boolean; created?: boolean; parameters?: Record<string, unknown>; scopeKey?: string; scopeLabel?: string; risk?: { critical: boolean; reason: string } }
  | { type: 'question-request'; id: string; question: string; options: Array<{ label: string; description?: string }>; multiSelect: boolean }
  | { type: 'plan-request'; id: string; plan: string }
  | { type: 'prompts-cancelled' }
  | { type: 'error'; message: string }
  | { type: 'confirmation-request'; title: string; message: string }
  | { type: 'settings'; settings: AppSettings }
  | { type: 'update-info'; info: UpdateInfo }
  | { type: 'provider-models'; providerId: string; models: ProviderModel[]; error?: string }
  | { type: 'conversation'; messages: ConversationMessage[]; events?: ConversationEvent[]; suggestions?: string[] }
  | { type: 'draft'; content: string; attachments: PromptAttachment[] }
  | { type: 'enhanced-prompt'; content: string }
  | { type: 'prompt-suggestion'; suggestions: string[] }
  | { type: 'guidance-added'; message: ConversationEvent }
  | { type: 'conversation-list'; conversations: Array<Pick<Conversation, 'id' | 'title' | 'updatedAt'>>; activeId: string }
  | { type: 'conversation-work'; conversationId: string; messageIndex: number; active: boolean; startedAt?: number }
  | { type: 'attachments'; attachments: PromptAttachment[] }
  | { type: 'browser-pick-state'; state: 'waiting' | 'done' | 'cancelled' | 'error'; message?: string }
  | { type: 'active-file'; attachment?: PromptAttachment }
  | { type: 'custom-agents'; agents: CustomAgentInfo[] }
  | { type: 'store-items'; items: StoreItem[] }
  | { type: 'store-status'; message: string; error?: boolean }
  | { type: 'store-update-status'; id: string; installed: boolean; updateAvailable: boolean }
  | { type: 'workspace-files'; entries: WorkspaceFileEntry[] }
  | { type: 'file-change'; change: FileChange }
  | { type: 'context-info'; usedTokens: number; maxTokens: number; reservedTokens: number; messagesTokens: number; toolTokens: number; systemTokens: number; vision?: boolean; reasoningLevels?: ReasoningMode[] }
  | { type: 'context-snapshot'; content: string; agent?: string; running?: boolean; redacting?: boolean; stats?: { usedTokens: number; maxTokens: number; reservedTokens: number; messagesTokens: number; toolTokens: number; systemTokens: number } }
  | { type: 'ready' }
  | { type: 'host-info'; kind: 'vscode' | 'desktop' | 'web'; workspace?: string }
  | { type: 'background-tasks'; shells: BackgroundShellInfo[] }
  | { type: 'browser-open-state'; state: 'ok' | 'error'; message?: string }
  | { type: 'projects'; projects: Array<{ name: string; path: string; active: boolean; working?: boolean }> }
  | { type: 'conversation-search-results'; query: string; results: ConversationSearchHit[]; projects: ProjectSummary[] }
  | { type: 'installed-items'; items: InstalledItem[] }
  | ({ type: 'memory-state' } & MemoryState)
  | { type: 'provider-status'; providerId: string; state: 'loading' | 'ok' | 'error'; message: string }
  | { type: 'selected-mode'; mode: ChatMode };

export type WebviewMessage =
  | { type: 'webview-ready' }
  | { type: 'mode-change'; mode: ChatMode }
  | { type: 'workspace-files-request' }
  | { type: 'user-message'; content: string; mode: ChatMode; attachments?: PromptAttachment[] }
  | { type: 'enhance-prompt'; content: string }
  | { type: 'draft-change'; content: string; attachments: PromptAttachment[] }
  | { type: 'agent-guidance'; content: string; references?: PromptAttachment[] }
  | { type: 'pick-files' }
  | { type: 'browser-pick' }
  | { type: 'browser-pick-cancel' }
  | { type: 'browser-open'; url?: string }
  | { type: 'attach-file-data'; files: Array<{ name: string; data: string }> }
  | { type: 'pick-folder' }
  | { type: 'attach-workspace-path'; path: string; kind: 'file' | 'folder' }
  | { type: 'new-conversation' }
  | { type: 'select-conversation'; id: string }
  | { type: 'delete-conversation'; id: string }
  | { type: 'message-action'; action: 'delete' | 'fork' | 'rewind'; role: 'user' | 'agent' | 'thinking'; content: string }
  | { type: 'undo-file-change'; change: FileChange }
  | { type: 'file-change-decision'; change: FileChange; decision: 'kept' | 'skipped' | 'undone' }
  | { type: 'open-file'; filePath: string; line?: number }
  | { type: 'open-diff'; change: FileChange }
  | { type: 'stop-agent' }
  | { type: 'compress-context' }
  | { type: 'context-snapshot-request'; agent?: string; masked?: boolean }
  | { type: 'background-tasks-request' }
  | { type: 'background-shell-kill'; id: string }
  | { type: 'approve'; id: string; scope?: 'once' | 'session'; scopeKey?: string }
  | { type: 'reject'; id: string; feedback?: string }
  | { type: 'question-answer'; id: string; answer?: string }
  | { type: 'plan-decision'; id: string; approved: boolean; feedback?: string }
  | { type: 'skip-all'; id: string }
  | { type: 'auto-approve-change'; enabled: boolean }
  | { type: 'settings-change'; settings: AppSettings }
  | { type: 'check-update'; force?: boolean }
  | { type: 'install-update' }
  | { type: 'test-provider'; provider: ProviderConfig }
  | { type: 'list-provider-models'; provider: ProviderConfig }
  | { type: 'open-agent-folder' }
  | { type: 'install-store-item'; id: string }
  | { type: 'uninstall-store-item'; id: string }
  | { type: 'check-store-update'; id: string }
  | { type: 'update-store-item'; id: string }
  | { type: 'search-store'; query: string }
  | { type: 'refresh-store' }
  | { type: 'open-folder' }
  | { type: 'project-switch'; path: string }
  | { type: 'project-remove'; path: string }
  | { type: 'conversation-search'; query: string }
  | { type: 'conversation-open'; workspaceId: string; conversationId: string; projectPath?: string }
  | { type: 'project-delete'; workspaceId: string; projectPath?: string }
  | { type: 'install-local'; pick: 'folder' | 'file' }
  | { type: 'remove-installed'; path: string }
  | { type: 'get-memory' }
  | { type: 'remove-memory'; target: 'user' | 'project'; entry: string };

export type AgentStatus = 'idle' | 'thinking' | 'tool' | 'error';

export interface CustomAgentInfo {
  id: string;
  name: string;
  description: string;
}

/** A saved conversation found by the global search (any project). */
export interface ConversationSearchHit {
  workspaceId: string;
  projectName: string;
  /** Unknown for history saved before projects recorded their folder. */
  projectPath?: string;
  conversationId: string;
  title: string;
  updatedAt: number;
  messageCount: number;
  matchIn: 'title' | 'text';
  /** Messages containing a query word. */
  matches: number;
  snippet?: string;
  snippetRole?: 'user' | 'agent';
}

/** A project with saved conversations (or open in the app), for the global search and project deletion. */
export interface ProjectSummary {
  workspaceId: string;
  name: string;
  path?: string;
  conversations: number;
  updatedAt: number;
  /** In the desktop sidebar (or the VS Code workspace). */
  open: boolean;
  active: boolean;
  working: boolean;
  /** The folder is still on disk, so the project can be opened. */
  exists: boolean;
}

/** A command the agent started with run_in_background (dev server, watcher), as shown in Background tasks. */
export interface BackgroundShellInfo {
  id: string;
  command: string;
  running: boolean;
  exitCode: number | null;
  startedAt: number;
  output: string;
}

/** What the agent keeps between conversations, as shown in Settings. */
export interface MemoryState {
  user: string[];
  project: string[];
  limits: { user: number; project: number };
}
