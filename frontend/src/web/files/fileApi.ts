import { api, ApiError } from '../api';

/** Calls to the server's file API for one project. */

export interface TreeEntry { name: string; path: string; dir: boolean; size: number; mtime: number; link: boolean; ignored: boolean }

export type FileData =
  | { kind: 'text'; path: string; content: string; etag: string; eol: 'lf' | 'crlf'; bom: boolean; size: number; mtime: number }
  | { kind: 'image' | 'binary' | 'too-large'; path: string; etag: string; size: number; mtime: number };

const base = (project: string) => `/api/projects/${encodeURIComponent(project)}`;

export const fileApi = {
  tree: (project: string, dir: string) => api<{ entries: TreeEntry[] }>('GET', `${base(project)}/tree?dir=${encodeURIComponent(dir)}`).then((result) => result.entries),
  find: (project: string, query: string) => api<{ entries: TreeEntry[]; truncated: boolean }>('GET', `${base(project)}/find?q=${encodeURIComponent(query)}`),
  read: (project: string, path: string) => api<FileData>('GET', `${base(project)}/file?path=${encodeURIComponent(path)}`),
  write: (project: string, body: { path: string; content: string; etag: string | null; eol: 'lf' | 'crlf'; bom: boolean }) => api<{ etag: string; created: boolean }>('POST', `${base(project)}/file`, body),
  operation: (project: string, body: { op: 'create-file' | 'mkdir' | 'rename' | 'copy' | 'delete' | 'restore' | 'extract'; path: string; to?: string; trash?: string }) => api<{ trash?: string; folder?: string }>('POST', `${base(project)}/fs`, body),
  rawUrl: (project: string, path: string, download = false) => `${base(project)}/raw?path=${encodeURIComponent(path)}${download ? '&download=1' : ''}`,

  /** Sends one file as the request body (no multipart); 409 when it exists and `overwrite` is off. */
  async upload(project: string, dir: string, file: File, overwrite = false): Promise<void> {
    const url = `${base(project)}/upload?dir=${encodeURIComponent(dir)}&name=${encodeURIComponent(file.name)}${overwrite ? '&overwrite=1' : ''}`;
    const response = await fetch(url, { method: 'POST', credentials: 'same-origin', headers: { 'X-Arzeno': '1', 'Content-Type': 'application/octet-stream' }, body: file });
    if (!response.ok) {
      const data = await response.json().catch(() => ({}));
      throw new ApiError(response.status, data?.error || response.statusText);
    }
  }
};

/** The details a 409 from a save carries: the version now on disk. */
export function conflictOf(error: unknown): { etag: string | null; content?: string } | undefined {
  if (!(error instanceof ApiError) || error.status !== 409) return undefined;
  const detail = error.detail || {};
  return { etag: typeof detail.etag === 'string' ? detail.etag : null, content: typeof detail.content === 'string' ? detail.content : undefined };
}

export function formatSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1048576).toFixed(1)} MB`;
}
