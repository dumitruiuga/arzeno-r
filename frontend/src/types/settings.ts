export type ProviderType = 'OpenAICompatible' | 'OpenAI' | 'Anthropic' | 'OpenRouter' | 'GoogleGemini';
export type ChatMode = 'agent' | 'ask' | 'plan' | `builtin:${string}` | string;

export interface ProviderConfig {
  id: string;
  name: string;
  type: ProviderType;
  baseUrl: string;
  model: string;
  modelContexts?: Record<string, number>;
  /** Whether each model accepts images: reported by the server, or set by the user in Settings. */
  modelVision?: Record<string, boolean>;
  /** USD per 1M tokens for models whose price is known (set by the user, or from the built-in table). */
  modelPricing?: Record<string, { input: number; output: number }>;
  apiKey: string;
}

export interface ProviderModel {
  id: string;
  contextLength?: number;
  /** True or false when the server says whether the model accepts images; undefined when it does not say. */
  vision?: boolean;
}

export interface McpServerConfig {
  id: string;
  name: string;
  command: string;
  args?: string[];
  env?: Record<string, string>;
  /** A server reached over HTTP (Streamable HTTP) instead of started as a command; `command` is empty then. */
  url?: string;
  /** Sent with every request to `url`, such as Authorization. */
  headers?: Record<string, string>;
  enabled: boolean;
  /**
   * How the server's tools reach the model: 'direct' lists them all, 'deferred' hides them until the model finds them
   * with tool_search, 'auto' (default) defers a server with more than 8 tools.
   */
  exposure?: 'auto' | 'direct' | 'deferred';
}

export interface PermissionRule {
  tool: string;
  matcher?: string;
  decision: 'allow' | 'deny' | 'ask';
}

/**
 * How much the model may think before it answers. 'auto' sends nothing and leaves the server's default;
 * 'off' asks the model not to think; 'low' / 'medium' / 'high' / 'xhigh' set the reasoning effort. Applied where the
 * server understands it: chat_template_kwargs on local servers (llama.cpp, vLLM: enable_thinking for Qwen3 and similar
 * templates, reasoning_effort for gpt-oss) and the reasoning parameter on OpenRouter.
 */
export type ReasoningMode = 'auto' | 'off' | 'low' | 'medium' | 'high' | 'xhigh';
export const REASONING_MODES: ReasoningMode[] = ['auto', 'off', 'low', 'medium', 'high', 'xhigh'];

/** The levels offered while the model's accepted ones are not known: all but 'xhigh', which few models take. */
export const DEFAULT_REASONING_MODES: ReasoningMode[] = ['auto', 'off', 'low', 'medium', 'high'];

const THINKING_MODES: ReasoningMode[] = ['low', 'medium', 'high', 'xhigh'];

/**
 * The levels to offer for a model, from the reasoning efforts its chat template accepts (as the server reports
 * them, e.g. Qwen 4: xhigh, high, low, off); undefined while they are not known. 'auto' is always there, 'off' only
 * when the template can turn thinking off.
 */
export function reasoningModesFor(efforts?: string[]): ReasoningMode[] | undefined {
  if (!efforts || efforts.length === 0) return undefined;
  const thinking = THINKING_MODES.filter((mode) => efforts.includes(mode));
  if (thinking.length === 0) return undefined;
  const canTurnOff = efforts.some((effort) => ['off', 'none', 'minimal'].includes(effort));
  return ['auto', ...(canTurnOff ? ['off' as ReasoningMode] : []), ...thinking];
}

/**
 * The level actually sent for a chosen one, given the offered levels: the choice itself when offered, else the
 * nearest thinking level (the higher one on a tie: medium becomes high where only low and high exist; off becomes
 * the lowest where thinking cannot be turned off).
 */
export function effectiveReasoningMode(chosen: ReasoningMode, offered: ReasoningMode[]): ReasoningMode {
  if (offered.includes(chosen)) return chosen;
  const thinking = THINKING_MODES.filter((mode) => offered.includes(mode));
  if (thinking.length === 0) return 'auto';
  if (chosen === 'off') return thinking[0];
  const rank = (mode: ReasoningMode) => THINKING_MODES.indexOf(mode);
  const target = rank(chosen);
  return [...thinking].sort((a, b) => Math.abs(rank(a) - target) - Math.abs(rank(b) - target) || rank(b) - rank(a))[0];
}

/** One command a hook runs. `matcher` is a regex on the tool name (PreToolUse / PostToolUse); empty matches every tool. */
export interface HookEntry {
  matcher?: string;
  command: string;
  /** Seconds before the command is stopped (default 30). */
  timeout?: number;
}

/**
 * Commands the user runs around the agent. The event is sent to the command as JSON on stdin; an exit code of 2
 * blocks (PreToolUse: the tool call is refused with the command's stderr; Stop: the agent continues with that
 * text), any other non-zero code only shows a warning.
 */
export interface HooksConfig {
  PreToolUse?: HookEntry[];
  PostToolUse?: HookEntry[];
  UserPromptSubmit?: HookEntry[];
  Stop?: HookEntry[];
}

export type WebSearchProvider = 'duckduckgo' | 'searxng' | 'brave' | 'tavily';

export interface WebSearchConfig {
  provider: WebSearchProvider;
  /** Base URL of a SearXNG instance (provider searxng). */
  url?: string;
  /** Name of the environment variable that holds the API key (brave, tavily); the key itself is never stored here. */
  apiKeyEnv?: string;
}

export interface LspServerConfig {
  command: string;
  args?: string[];
  /** File extensions the server handles, with the dot (".ts"). */
  extensions: string[];
  languageId?: string;
}

/** How shell commands are confined: 'off' runs them as the user; the others need bubblewrap (Linux, the Docker server). */
export type SandboxMode = 'off' | 'workspace-write' | 'read-only';

/** What to look for. Secrets are on by default; personal data is opt-in because masking it can break a task. */
export interface RedactionConfig {
  enabled: boolean;
  /** Only mask what goes to providers outside this machine and its local network (default on). */
  externalOnly: boolean;
  categories: Record<RedactionCategory, boolean>;
  /** Extra things to hide: plain text, or a regular expression written as /pattern/. */
  customPatterns: string[];
}

export type RedactionCategory = 'apiKeys' | 'privateKeys' | 'connectionStrings' | 'envValues' | 'email' | 'phone' | 'iban' | 'cnp' | 'card' | 'entropy';

export const REDACTION_CATEGORIES: RedactionCategory[] = ['apiKeys', 'privateKeys', 'connectionStrings', 'envValues', 'email', 'phone', 'iban', 'cnp', 'card', 'entropy'];

export const DEFAULT_REDACTION: RedactionConfig = {
  enabled: true,
  externalOnly: true,
  categories: { apiKeys: true, privateKeys: true, connectionStrings: true, envValues: true, email: false, phone: false, iban: false, cnp: false, card: false, entropy: true },
  customPatterns: []
};

export interface AppSettings {
  activeProviderId: string;
  providers: ProviderConfig[];
  maxIterations: number;
  /** When true, maxIterations is raised to the marathon cap so long jobs run to completion. */
  marathonMode?: boolean;
  maxContextK: number;
  /** Whether compaction runs during a request (default on). */
  contextCompactionEnabled?: boolean;
  /** What compaction does when the context fills up: 'clear' only clears old tool results, 'drop' also removes older messages. */
  contextCompactionStrategy?: 'clear' | 'drop';
  /** How many of the newest messages stay untouched while older ones are compacted (default 8). */
  keepRecentMessages?: number;
  contextCompactionThreshold: number;
  autoApplyEdits: boolean;
  timeoutSeconds: number;
  streamResponses: boolean;
  temperature: number;
  repeatPenalty: number;
  reasoning: ReasoningMode;
  autoApproveTools: boolean;
  mcpServers: McpServerConfig[];
  permissionRules: PermissionRule[];
  hooks?: HooksConfig;
  webSearch?: WebSearchConfig;
  /** Language servers for the lsp tool, by name; typescript, python, go and rust servers are found on their own. */
  lspServers?: Record<string, LspServerConfig>;
  sandbox?: SandboxMode;
  /** Seconds before a tool call that does not end by itself is stopped (0 = never). Shell commands have their own timeout. */
  toolTimeoutSeconds?: number;
  /** Cost guard: USD spent on model requests in one run before the agent forces a final answer (undefined/0 = no limit). */
  maxCostUsd?: number;
  /** Tool output longer than this many characters is saved to a file and replaced by its start, end and the file's path (0 = never). */
  spillThresholdChars?: number;
  /** Strip colour codes, progress redraws and repeated lines from terminal output before it enters the conversation (default on). */
  compactToolOutput?: boolean;
  /** Offer rarely used built-in tools (lsp, goal, schedule, worktree, terminal, skill install) only after the model asks for them with tool_search. Saves prompt tokens on every request. */
  deferRareTools?: boolean;
  /** Shorten the results of one round of tool calls so that together they fit what is left of the context window. */
  capToolRound?: boolean;
  /** Checkpoint the project folder before each turn (private git repo outside the project) so Rewind can also restore files changed by shell commands. */
  turnSnapshots?: boolean;
  /** Run shell commands without variables whose names look like secrets (KEY, TOKEN, SECRET, PASSWORD...). */
  scrubShellEnvironment?: boolean;
  /** Hides keys, tokens and personal data from the model (see Redactor). */
  redaction?: RedactionConfig;
}

/**
 * Context window used for a run: the active model's own size when it is known (detected or saved in
 * modelContexts); "Fallback context" (maxContextK) only for models whose size is unknown.
 */
export function resolveContextWindow(settings: Pick<AppSettings, 'providers' | 'activeProviderId' | 'maxContextK'>): { tokens: number; source: 'model' | 'fallback' } {
  const provider = settings.providers.find((item) => item.id === settings.activeProviderId) || settings.providers[0];
  const modelContext = provider?.modelContexts?.[provider.model];
  if (modelContext && modelContext > 0) return { tokens: modelContext, source: 'model' };
  return { tokens: (settings.maxContextK > 0 ? settings.maxContextK : 120) * 1000, source: 'fallback' };
}

/** Families known to accept images, for servers that do not report it (OpenAI, Anthropic, Gemini and others). */
const VISION_MODEL_NAMES = /gpt-4o|gpt-4\.1|gpt-4-turbo|gpt-5|\bo[134](?:-|$)|claude-(?:3|sonnet|opus|haiku|fable)|gemini|gemma-?3|llava|vision|[-_.]vl\b|-vl-|qwen[\d.]*-?vl|qvq|pixtral|mistral-small-3|minicpm-v|moondream|internvl|idefics|smolvlm|llama-?4|kimi-vl/i;

export function guessVisionFromName(model: string): boolean | undefined {
  return VISION_MODEL_NAMES.test(model) ? true : undefined;
}

/**
 * Whether the active model accepts images: what the server reported or the user set, else a guess from the model
 * name. undefined means unknown: images the user attaches are still sent, automatic screenshots are not.
 */
export function resolveModelVision(settings: Pick<AppSettings, 'providers' | 'activeProviderId'>): boolean | undefined {
  const provider = settings.providers.find((item) => item.id === settings.activeProviderId) || settings.providers[0];
  if (!provider?.model) return undefined;
  return provider.modelVision?.[provider.model] ?? guessVisionFromName(provider.model);
}

export const DEFAULT_SETTINGS: AppSettings = {
  activeProviderId: 'ollama-local',
  providers: [
    {
      id: 'ollama-local',
      name: 'Ollama (local)',
      type: 'OpenAICompatible',
      baseUrl: 'http://localhost:11434/v1',
      model: 'llama3.1:8b',
      apiKey: ''
    }
  ],
  maxIterations: 160,
  marathonMode: false,
  maxContextK: 120,
  contextCompactionEnabled: true,
  contextCompactionStrategy: 'clear',
  keepRecentMessages: 8,
  contextCompactionThreshold: 0.75,
  autoApplyEdits: false,
  timeoutSeconds: 180,
  streamResponses: true,
  temperature: 0.2,
  repeatPenalty: 1.1,
  reasoning: 'auto',
  autoApproveTools: false,
  mcpServers: [],
  permissionRules: [],
  hooks: {},
  webSearch: { provider: 'duckduckgo' },
  lspServers: {},
  sandbox: 'off',
  toolTimeoutSeconds: 600,
  maxCostUsd: undefined,
  spillThresholdChars: 30000,
  compactToolOutput: true,
  deferRareTools: true,
  capToolRound: true,
  turnSnapshots: true,
  scrubShellEnvironment: false,
  redaction: DEFAULT_REDACTION
};

