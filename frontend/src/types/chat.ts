export interface ChatMessage {
  role: 'system' | 'user' | 'assistant' | 'tool';
  content: string | Array<{ type: 'text' | 'image_url'; text?: string; image_url?: { url: string } }>;
  name?: string;
  tool_call_id?: string;
  tool_calls?: Array<{
    id: string;
    type: 'function';
    function: { name: string; arguments: string };
  }>;
}

export interface ToolDefinition {
  name: string;
  description: string;
  parameters: Record<string, any>;
  /** Not offered to the model until it finds the tool with tool_search (large MCP servers keep the prompt small this way). */
  deferred?: boolean;
}

export interface FileChange {
  filePath: string;
  oldContent: string;
  newContent: string;
  created: boolean;
}

export interface ToolCall {
  id: string;
  name: string;
  parameters: Record<string, any>;
  /** Set when the arguments the model wrote were not valid JSON (for example cut off at the output limit). */
  invalidArguments?: boolean;
  /** The raw argument text when it was not valid JSON, so a write cut off at the output limit can be salvaged. */
  rawArguments?: string;
}

export interface ChatRequest {
  messages: ChatMessage[];
  temperature?: number;
  repeat_penalty?: number;
  max_tokens?: number;
  /** Reasoning level for this request; omitted or 'auto' leaves the server's default. */
  reasoning?: 'auto' | 'off' | 'low' | 'medium' | 'high' | 'xhigh';
}

/** A tool call the model is still writing (streaming): which tool, for which file, and how much of it so far. */
export interface ToolCallProgress {
  name: string;
  /** file_path (or path) from the arguments written so far, once it is complete. */
  target?: string;
  /** Approximate tokens of arguments written so far. */
  tokens: number;
  /** The end of the file text, command or search being written, shown under the status. */
  preview?: string;
  /** The call's id and raw arguments so far, for the agent (a part written past its size is stopped and saved); not sent to the UI. */
  id?: string;
  arguments?: string;
}

export interface ChatCompletionResponse {
  content: string;
  tool_calls: ToolCall[];
  stop_reason: string;
  reasoning?: string;
  metrics?: GenerationMetrics;
  /** Set when Arzeno stopped the reply because a write_file part ran past the part size: the lines written by then. */
  partCutAtLines?: number;
}

export interface GenerationMetrics {
  tokens: number;
  durationMs: number;
  tokensPerSecond: number;
  promptTokens?: number;
  completionTokens?: number;
  totalTokens?: number;
  /** promptTokens was estimated locally because the server did not report usage. */
  promptTokensEstimated?: boolean;
  /** USD cost of this generation, when the model has a known price (see utils/Pricing). */
  costUsd?: number;
  /** Where the price came from: 'saved' (user-set per model) or 'table' (built-in price table). */
  pricingSource?: 'saved' | 'table';
}

export interface PromptAttachment {
  path: string;
  kind: 'file' | 'folder' | 'image' | 'pasted-text' | 'element';
  content?: string;
}

export interface WorkspaceFileEntry {
  path: string;
  kind: 'file' | 'folder';
}

export interface PendingEdit {
  id: string;
  fileName: string;
  oldContent: string;
  newContent: string;
}

export interface AgentEvent {
  type: 'message';
  role: 'agent' | 'thinking' | 'tool';
  content: string;
  tool?: string;
}
