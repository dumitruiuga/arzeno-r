/**
 * Calls to the server's HTTP API. Cookies carry the session (HttpOnly: this code never sees a token); every change
 * sends X-Arzeno, which the server requires together with a same-origin Origin. A 401 triggers one refresh of the
 * session and a retry; when that fails too, the page goes back to the sign-in screen.
 */
export class ApiError extends Error {
  /** The whole JSON body of the error response (a save conflict carries the version on disk). */
  constructor(readonly status: number, message: string, readonly detail?: any) {
    super(message);
  }
}

let signedOutHandler: () => void = () => undefined;

export function onSignedOut(handler: () => void): void {
  signedOutHandler = handler;
}

async function request<T>(method: string, url: string, body?: unknown): Promise<T> {
  const headers: Record<string, string> = {};
  if (method !== 'GET') headers['X-Arzeno'] = '1';
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  const response = await fetch(url, { method, credentials: 'same-origin', headers, body: body !== undefined ? JSON.stringify(body) : undefined });
  let data: any = {};
  try { data = await response.json(); } catch { /* empty body */ }
  if (!response.ok) throw new ApiError(response.status, data?.error || response.statusText || `HTTP ${response.status}`, data);
  return data as T;
}

export type RefreshResult = 'ok' | 'denied' | 'offline';
let refreshing: Promise<RefreshResult> | undefined;

/**
 * Replaces the session's tokens (one request at a time, shared by everyone who needs it). "denied": the session is
 * over; "offline": the server could not be reached (restarting), so the session may still be fine.
 */
export function refreshSession(): Promise<RefreshResult> {
  if (!refreshing) {
    refreshing = request('POST', '/api/auth/refresh', {})
      .then((): RefreshResult => 'ok', (error): RefreshResult => error instanceof ApiError && error.status === 401 ? 'denied' : 'offline')
      .finally(() => { refreshing = undefined; });
  }
  return refreshing;
}

export async function api<T = any>(method: 'GET' | 'POST' | 'DELETE', url: string, body?: unknown): Promise<T> {
  try {
    return await request<T>(method, url, body);
  } catch (error) {
    if (!(error instanceof ApiError) || error.status !== 401 || url.startsWith('/api/auth/')) throw error;
    const renewed = await refreshSession();
    if (renewed === 'ok') return request<T>(method, url, body);
    if (renewed === 'denied') signedOutHandler();
    throw error;
  }
}

export interface AuthState { setupRequired: boolean; authenticated: boolean; username?: string; insecureHttp?: boolean }
export interface ProjectRow { name: string; working: boolean; hidden: boolean; trusted?: boolean }
