import React, { useEffect, useRef, useState } from 'react';
import { ConversationSearchData, ConversationSearchPanel, ConversationSearchTab } from '../webview/ConversationSearch';
import { IconSearch } from '../webview/Icons';
import { ConversationSearchHit, ProjectSummary, WebviewMessage } from '../types';
import { api, ApiError, ProjectRow } from './api';
import { useTexts } from './texts';

export function openProject(name: string): void {
  location.href = `/?project=${encodeURIComponent(name)}`;
}

function hostOf(url: string): string | undefined {
  try {
    const parsed = new URL(url.trim());
    return parsed.protocol === 'https:' ? parsed.host.toLowerCase() : undefined;
  } catch {
    return undefined;
  }
}

/** Suggests a folder name from a repository address (.../TNTTAX-Backend.git gives TNTTAX-Backend). */
function nameFromUrl(url: string): string {
  const last = url.trim().replace(/\/+$/, '').split('/').pop() || '';
  return last.replace(/\.git$/i, '').replace(/[^A-Za-z0-9._-]/g, '-').replace(/^[^A-Za-z0-9]+/, '').slice(0, 64);
}

/** Folder name suggested by an archive's file name ("my-app-main.zip" gives "my-app-main"). */
function nameFromArchive(file: string): string {
  return file.replace(/\.(zip|tgz|tar\.gz|tar)$/i, '').replace(/[^A-Za-z0-9._-]/g, '-').replace(/^[^A-Za-z0-9]+/, '').slice(0, 64);
}

/** Creates a project from an archive: the file goes up as is, the server unpacks it. */
async function importArchive(name: string, file: File): Promise<string> {
  const response = await fetch(`/api/projects/import?name=${encodeURIComponent(name)}&file=${encodeURIComponent(file.name)}`, {
    method: 'POST', credentials: 'same-origin', headers: { 'X-Arzeno': '1', 'Content-Type': 'application/octet-stream' }, body: file
  });
  const data = await response.json().catch(() => ({}));
  if (!response.ok) throw new ApiError(response.status, data?.error || response.statusText);
  return data.name || name;
}

export function NewProjectForm({ onCreated, autoFocus, onCredentialsSaved, refresh = 0 }: { onCreated: (name: string) => void; autoFocus?: boolean; onCredentialsSaved?: () => void; refresh?: number }) {
  const text = useTexts();
  const [mode, setMode] = useState<'empty' | 'git' | 'archive'>('empty');
  const [archive, setArchive] = useState<File | undefined>();
  const [name, setName] = useState('');
  const [gitUrl, setGitUrl] = useState('');
  const [showAccess, setShowAccess] = useState(false);
  const [gitUser, setGitUser] = useState('');
  const [token, setToken] = useState('');
  const [saved, setSaved] = useState<Array<{ host: string; username: string }>>([]);
  /** The saved account to clone with; empty takes the host's default (the one saved last). */
  const [account, setAccount] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const host = mode === 'git' ? hostOf(gitUrl) : undefined;
  const accounts = host ? saved.filter((item) => item.host === host) : [];
  useEffect(() => {
    api<{ credentials: Array<{ host: string; username: string }> }>('GET', '/api/git-credentials').then((result) => setSaved(result.credentials), () => undefined);
  }, [refresh]);
  useEffect(() => { setAccount(''); }, [host]);
  return <form className="aw-new-project" onSubmit={async (event) => {
    event.preventDefault();
    setBusy(true);
    setError('');
    try {
      if (mode === 'archive') {
        if (!archive) return;
        onCreated(await importArchive(name.trim(), archive));
        return;
      }
      if (host && token.trim()) {
        const result = await api<{ credentials: Array<{ host: string; username: string }> }>('POST', '/api/git-credentials', { host, username: gitUser.trim(), token: token.trim() });
        setSaved(result.credentials);
        setAccount('');
        setToken('');
        onCredentialsSaved?.();
      }
      const result = await api<{ name: string }>('POST', '/api/projects', { name: name.trim(), gitUrl: mode === 'git' ? gitUrl.trim() || undefined : undefined, gitUser: mode === 'git' && account ? account : undefined });
      onCreated(result.name);
    } catch (failure: any) {
      setError(failure?.message || String(failure));
      if (failure instanceof ApiError && /access token/i.test(failure.message)) setShowAccess(true);
    } finally {
      setBusy(false);
    }
  }}>
    <div className="aw-modes" role="tablist">
      {(['empty', 'git', 'archive'] as const).map((item) => <button key={item} type="button" role="tab" aria-selected={mode === item} className={mode === item ? 'aw-mode-on' : ''} onClick={() => { setMode(item); setError(''); }}>
        {text(item === 'empty' ? 'newProjectEmpty' : item === 'git' ? 'newProjectGit' : 'newProjectArchive')}
      </button>)}
    </div>
    {mode === 'git' && <label>{text('gitUrl')}<input autoFocus={autoFocus} value={gitUrl} onChange={(event) => { const next = event.target.value; if (!name || name === nameFromUrl(gitUrl)) setName(nameFromUrl(next)); setGitUrl(next); }} spellCheck={false} placeholder="https://github.com/user/repo.git" /></label>}
    {mode === 'archive' && <label>{text('archiveFile')}<input type="file" accept=".zip,.tar.gz,.tgz,.tar,application/zip,application/gzip,application/x-tar" onChange={(event) => {
      const file = event.target.files?.[0];
      setArchive(file);
      if (file && (!name || name === nameFromArchive(archive?.name || ''))) setName(nameFromArchive(file.name));
    }} /></label>}
    <label>{text('projectName')}<input autoFocus={autoFocus && mode === 'empty'} value={name} onChange={(event) => setName(event.target.value)} spellCheck={false} placeholder="my-app" /></label>
    {mode === 'empty' && <p className="aw-muted aw-small">{text('newProjectEmptyHint')}</p>}
    {host && <div className="aw-access">
      <label className="aw-check"><input type="checkbox" checked={showAccess} onChange={(event) => setShowAccess(event.target.checked)} />{text('privateAccess')}</label>
      {accounts.length === 1 && <p className="aw-muted aw-small">{text('gitTokenSaved', { host })}</p>}
      {accounts.length > 1 && <label>{text('gitAccount')}<select value={account} onChange={(event) => setAccount(event.target.value)}>
        <option value="">{text('gitAccountDefault', { user: accounts[0].username })}</option>
        {accounts.map((item) => <option key={item.username} value={item.username}>{item.username}</option>)}
      </select></label>}
      {showAccess && <>
        <label>{text('gitUser')}<input value={gitUser} onChange={(event) => setGitUser(event.target.value)} spellCheck={false} autoComplete="off" placeholder="x-access-token" /></label>
        <label>{text('gitToken')}<input type="password" value={token} onChange={(event) => setToken(event.target.value)} spellCheck={false} autoComplete="off" placeholder="github_pat_..." /></label>
        <p className="aw-muted aw-small">{text('gitTokenHint', { host })}</p>
      </>}
    </div>}
    {error && <p className="aw-error">{error}</p>}
    <button className="btn btn-primary" disabled={busy || !name.trim() || (mode === 'archive' && !archive) || (mode === 'git' && !gitUrl.trim())}>{busy ? text(mode === 'archive' ? 'importing' : 'creating') : text('create')}</button>
  </form>;
}

/** Saved Git access tokens (hosts and user names only; tokens never come back from the server). */
function GitAccess({ refresh, onChanged }: { refresh: number; onChanged: () => void }) {
  const text = useTexts();
  const [items, setItems] = useState<Array<{ host: string; username: string }> | undefined>();
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [host, setHost] = useState('github.com');
  const [user, setUser] = useState('');
  const [token, setToken] = useState('');
  const [saving, setSaving] = useState(false);
  const load = () => api<{ credentials: Array<{ host: string; username: string }> }>('GET', '/api/git-credentials').then((result) => setItems(result.credentials), (failure) => setError(failure?.message || String(failure)));
  // Reloaded whenever the new-project form saves a token, so both show the same list.
  useEffect(() => { void load(); }, [refresh]);
  return <section className="aw-card aw-section aw-git-access">
    <h2>{text('gitAccess')}</h2>
    <p className="aw-muted aw-small">{text('gitAccessIntro')}</p>
    {error && <p className="aw-error">{error}</p>}
    {notice && <p className="aw-muted">{notice}</p>}
    {items?.length === 0 && <p className="aw-muted">{text('noGitAccess')}</p>}
    {items?.map((item) => <div key={`${item.host} ${item.username}`} className="aw-git-row">
      <span><strong>{item.host}</strong> <span className="aw-muted">{item.username}</span></span>
      <button className="btn btn-small btn-quiet" onClick={() => { if (window.confirm(text('removeTokenConfirm', { host: item.host }))) void api('DELETE', `/api/git-credentials/${encodeURIComponent(item.host)}?user=${encodeURIComponent(item.username)}`).then(onChanged, (failure) => setError(failure?.message || String(failure))); }}>{text('remove')}</button>
    </div>)}
    <form className="aw-access aw-git-add" onSubmit={async (event) => {
      event.preventDefault();
      const cleanHost = host.trim().toLowerCase().replace(/^https?:\/\//, '').replace(/\/.*$/, '');
      setSaving(true);
      setError('');
      setNotice('');
      try {
        await api('POST', '/api/git-credentials', { host: cleanHost, username: user.trim(), token: token.trim() });
        setToken('');
        setNotice(text('gitAccessSaved', { host: cleanHost }));
        onChanged();
      } catch (failure: any) {
        setError(failure?.message || String(failure));
      } finally {
        setSaving(false);
      }
    }}>
      <strong>{text('addGitAccess')}</strong>
      <label>{text('gitHostLabel')}<input value={host} onChange={(event) => setHost(event.target.value)} spellCheck={false} autoComplete="off" placeholder="github.com" /></label>
      <label>{text('gitUser')}<input value={user} onChange={(event) => setUser(event.target.value)} spellCheck={false} autoComplete="off" placeholder="x-access-token" /></label>
      <label>{text('gitToken')}<input type="password" value={token} onChange={(event) => setToken(event.target.value)} spellCheck={false} autoComplete="new-password" placeholder="github_pat_..." /></label>
      <p className="aw-muted aw-small">{text('gitUserLabelHint')}</p>
      <p className="aw-muted aw-small">{text('gitTokenHint', { host: host.trim() || 'github.com' })}</p>
      <div><button className="btn btn-small btn-primary" disabled={saving || !host.trim() || !token.trim()}>{text('saveGitAccess')}</button></div>
    </form>
    <details className="aw-git-help">
      <summary>{text('gitHelpTitle')}</summary>
      <p>{text('gitHelpGithub')} <a href="https://github.com/settings/personal-access-tokens/new" target="_blank" rel="noreferrer noopener">github.com/settings/personal-access-tokens/new</a></p>
      <p>{text('gitHelpGitlab')} <a href="https://gitlab.com/-/user_settings/personal_access_tokens" target="_blank" rel="noreferrer noopener">gitlab.com/-/user_settings/personal_access_tokens</a></p>
      <p>{text('gitHelpAzure')}</p>
      <p>{text('gitHelpOther')}</p>
    </details>
  </section>;
}

export function NewProjectDialog({ onClose }: { onClose: () => void }) {
  const text = useTexts();
  return <div className="aw-overlay" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
    <div className="aw-card aw-dialog">
      <h2>{text('newProject')}</h2>
      <NewProjectForm autoFocus onCreated={openProject} />
      <div className="aw-actions"><button className="btn" onClick={onClose}>{text('cancel')}</button></div>
    </div>
  </div>;
}

/** Folder name of a project path given by the server (its last segment, whichever separator it uses). */
function projectOfPath(projectPath?: string): string {
  return (projectPath || '').split(/[\\/]/).filter(Boolean).pop() || '';
}

/**
 * The same search over every project's conversations as inside a project (Ctrl+Shift+F), here on the projects page:
 * the shared panel, answered by the server's /api/search instead of a running chat.
 */
function ProjectsSearch({ initialTab, onClose }: { initialTab: ConversationSearchTab; onClose: () => void }) {
  const [data, setData] = useState<ConversationSearchData | undefined>();
  const latest = useRef('');
  const search = async (query: string) => {
    latest.current = query;
    try {
      const result = await api<{ results: ConversationSearchHit[]; projects: ProjectSummary[] }>('GET', `/api/search?q=${encodeURIComponent(query)}`);
      if (latest.current === query) setData({ query, results: result.results, projects: result.projects });
    } catch {
      if (latest.current === query) setData({ query, results: [], projects: [] });
    }
  };
  const onMessage = (message: WebviewMessage) => {
    if (message.type === 'conversation-search') {
      void search(message.query);
    } else if (message.type === 'conversation-open') {
      const name = projectOfPath(message.projectPath);
      if (name) void api('POST', `/api/projects/${encodeURIComponent(name)}/conversation`, { conversationId: message.conversationId }).then(() => openProject(name), () => undefined);
    } else if (message.type === 'project-switch') {
      const name = projectOfPath(message.path);
      if (name) openProject(name);
    } else if (message.type === 'project-delete') {
      void api('POST', '/api/history/delete', { workspaceId: message.workspaceId, projectPath: message.projectPath }).then(() => search(latest.current), () => undefined);
    }
  };
  return <ConversationSearchPanel data={data} initialTab={initialTab} activeConversationId="" onMessage={onMessage} onClose={onClose} />;
}

/** The project list: open, create (empty or cloned), show again in the sidebar, or move to the trash. */
export function ProjectsPage({ header }: { header: React.ReactNode }) {
  const text = useTexts();
  const [projects, setProjects] = useState<ProjectRow[] | undefined>();
  const [root, setRoot] = useState('');
  const [error, setError] = useState('');
  const [deleting, setDeleting] = useState<string | undefined>();
  const [confirmName, setConfirmName] = useState('');
  /** Bumped when a token is saved or removed: the form and the Git access list both reload. */
  const [gitVersion, setGitVersion] = useState(0);
  const gitChanged = () => setGitVersion((value) => value + 1);
  const [searchTab, setSearchTab] = useState<ConversationSearchTab | undefined>();
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.ctrlKey && event.shiftKey && event.key.toLowerCase() === 'f') {
        event.preventDefault();
        setSearchTab((current) => current || 'conversations');
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  const load = async () => {
    try {
      const result = await api<{ projects: ProjectRow[]; root: string }>('GET', '/api/projects');
      setProjects(result.projects);
      setRoot(result.root);
    } catch (failure: any) {
      setError(failure?.message || String(failure));
    }
  };
  useEffect(() => { void load(); }, []);

  const act = async (work: () => Promise<unknown>) => {
    setError('');
    try {
      await work();
      await load();
    } catch (failure: any) {
      setError(failure?.message || String(failure));
    }
  };

  return <div className="aw-shell">
    {header}
    <main className="aw-projects">
      <h1>{text('projects')}</h1>
      {root && <p className="aw-muted">{text('projectsIntro', { root })}</p>}
      {error && <p className="aw-error">{error}</p>}
      <button type="button" className="aw-search-trigger" onClick={() => setSearchTab('conversations')}>
        <IconSearch size={16} /><span>{text('searchConversations')}</span><kbd>Ctrl ⇧ F</kbd>
      </button>
      <ul className="aw-project-list">
        {projects?.length === 0 && <li className="aw-muted">{text('noProjects')}</li>}
        {projects?.map((project) => <li key={project.name} className="aw-project">
          <button className="aw-project-name" onClick={() => openProject(project.name)}>
            {project.name}
            {project.working && <span className="aw-badge aw-badge-working">{text('working')}</span>}
            {project.hidden && <span className="aw-badge">{text('hidden')}</span>}
            {project.trusted === false && <span className="aw-badge aw-badge-warn" title={text('untrustedHint')}>{text('untrusted')}</span>}
          </button>
          <div className="aw-project-actions">
            {project.hidden && <button className="btn btn-small btn-quiet" onClick={() => act(() => api('POST', `/api/projects/${encodeURIComponent(project.name)}/visibility`, { hidden: false }))}>{text('show')}</button>}
            {project.trusted === false && <button className="btn btn-small btn-quiet" title={text('untrustedHint')} onClick={() => { if (window.confirm(text('trustConfirm', { name: project.name }))) void act(() => api('POST', `/api/projects/${encodeURIComponent(project.name)}/trust`, { trusted: true })); }}>{text('trust')}</button>}
            <a className="btn btn-small btn-quiet" href={`/api/projects/${encodeURIComponent(project.name)}/archive`} download title={text('downloadZipHint')}>{text('downloadZip')}</a>
            <button className="btn btn-small" onClick={() => openProject(project.name)}>{text('open')}</button>
            <button className="btn btn-small btn-quiet" onClick={() => { setDeleting(project.name); setConfirmName(''); }}>{text('delete')}</button>
          </div>
        </li>)}
      </ul>
      <section className="aw-card aw-section">
        <h2>{text('newProject')}</h2>
        <NewProjectForm refresh={gitVersion} onCreated={openProject} onCredentialsSaved={gitChanged} />
      </section>
      <GitAccess refresh={gitVersion} onChanged={gitChanged} />
    </main>
    {searchTab && <ProjectsSearch initialTab={searchTab} onClose={() => { setSearchTab(undefined); void load(); }} />}
    {deleting && <div className="aw-overlay" onMouseDown={(event) => { if (event.target === event.currentTarget) setDeleting(undefined); }}>
      <form className="aw-card aw-dialog" onSubmit={(event) => {
        event.preventDefault();
        const name = deleting;
        setDeleting(undefined);
        void act(() => api('DELETE', `/api/projects/${encodeURIComponent(name)}`));
      }}>
        <h2>{text('deleteProjectTitle', { name: deleting })}</h2>
        <p className="aw-muted">{text('deleteProjectDetail')}</p>
        <input autoFocus value={confirmName} onChange={(event) => setConfirmName(event.target.value)} spellCheck={false} placeholder={deleting} />
        <div className="aw-actions">
          <button type="button" className="btn" onClick={() => setDeleting(undefined)}>{text('cancel')}</button>
          <button className="btn btn-danger" disabled={confirmName !== deleting}>{text('delete')}</button>
        </div>
      </form>
    </div>}
  </div>;
}
