import { FileChange, GenerationMetrics, PromptAttachment } from '../types';

export const LARGE_PASTE_THRESHOLD = 4000;
/** Longest side of an image sent to the model: larger photos cost far more tokens and upload time for no gain. */
export const MAX_IMAGE_SIDE = 1600;
/** A file from this device travels as one base64 message (a third larger), and the server accepts 50 MB. */
export const MAX_DEVICE_FILE_BYTES = 30 * 1024 * 1024;

export function readFileAsDataUrl(file: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => (typeof reader.result === 'string' ? resolve(reader.result) : reject(new Error('unreadable file')));
    reader.onerror = () => reject(reader.error);
    reader.readAsDataURL(file);
  });
}

/** Scales an image down to MAX_IMAGE_SIDE (JPEG); small images and GIFs are kept as they are. */
export function shrinkImage(dataUrl: string): Promise<string> {
  if (/^data:image\/gif/i.test(dataUrl)) return Promise.resolve(dataUrl);
  return new Promise((resolve) => {
    const image = new Image();
    image.onload = () => {
      const scale = Math.min(1, MAX_IMAGE_SIDE / Math.max(image.naturalWidth, image.naturalHeight));
      if (scale === 1 && dataUrl.length < 1_500_000) { resolve(dataUrl); return; }
      const canvas = document.createElement('canvas');
      canvas.width = Math.round(image.naturalWidth * scale);
      canvas.height = Math.round(image.naturalHeight * scale);
      const context = canvas.getContext('2d');
      if (!context) { resolve(dataUrl); return; }
      context.fillStyle = '#fff';
      context.fillRect(0, 0, canvas.width, canvas.height);
      context.drawImage(image, 0, 0, canvas.width, canvas.height);
      resolve(canvas.toDataURL('image/jpeg', 0.88));
    };
    image.onerror = () => resolve(dataUrl);
    image.src = dataUrl;
  });
}
export const FILE_EXTENSIONS = 'ts|tsx|js|jsx|mjs|cjs|json|md|mdx|cs|csproj|sln|py|go|rs|java|kt|swift|rb|php|c|h|cpp|hpp|css|scss|less|html|htm|xml|xaml|yml|yaml|toml|ini|sql|sh|ps1|bat|vue|svelte|txt|env|config|props|razor|cshtml';
export const INLINE_PATH = new RegExp(`^((?:[A-Za-z]:[\\\\/])?[\\w@.\\-\\\\/]+\\.(?:${FILE_EXTENSIONS}))(?::(\\d+)(?:-\\d+)?)?$`, 'i');

export const isExecutingPlaceholder = (content: string): boolean =>
  /^(?:FILE_PATH: [^\n]+\n)?\s*Executing\.\.\.\s*$/.test(content);
export const containsToolMarkup = (content: string): boolean => /<tool_call\b|<function=[^>]+>/i.test(content);
export const removeToolMarkup = (content: string): string => content
  .replace(/(?:<tool_call>\s*)?<function=[^>]+>[\s\S]*?<\/function>(?:\s*<\/tool_call>)?/gi, '')
  .replace(/<tool_call>\s*[\s\S]*?\s*<\/tool_call>/gi, '')
  .replace(/<\/?(?:tool_call|function(?:=[^>]+)?|parameter(?:=[^>]+)?)\s*>/gi, '')
  .replace(/\n{3,}/g, '\n\n')
  .trim();
export const sanitizeTimelineItem = (item: any): any | undefined => {
  if (item?.type !== 'message' || item.role !== 'agent') return item;
  const content = removeToolMarkup(String(item.content || ''));
  return content ? { ...item, content } : undefined;
};
export const extractMarkdownDocument = (content: string): string | undefined => {
  const match = content.trim().match(/^```(?:md|markdown)\s*\n([\s\S]*?)\n```$/i);
  return match?.[1];
};
export const baseName = (filePath: string): string => filePath.split(/[\\/]/).filter(Boolean).pop() || filePath;
export const folderOf = (filePath: string): string => {
  const parts = filePath.replace(/\\/g, '/').split('/').filter(Boolean);
  parts.pop();
  return parts.slice(-3).join('/');
};
export const formatTokens = (value: number): string => value >= 1000 ? `${(value / 1000).toFixed(value >= 10000 ? 0 : 1)}K` : String(value);
export const formatDuration = (ms: number): string => {
  const seconds = Math.max(0, Math.round(ms / 1000));
  return seconds >= 60 ? `${Math.floor(seconds / 60)}m ${String(seconds % 60).padStart(2, '0')}s` : `${(ms / 1000).toFixed(seconds < 10 ? 1 : 0)}s`;
};

export type TimelineItem =
  | { type: 'message'; role: string; content: string; streaming?: boolean; references?: PromptAttachment[]; metrics?: GenerationMetrics }
  | { type: 'tool'; tool: string; content: string }
  | { type: 'file-change'; change: FileChange; decision?: 'kept' | 'skipped' | 'undone' };

export type OpenPath = (filePath: string, line?: number) => void;

