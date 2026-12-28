import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { api } from '../api';
import { DiffDialog } from '../HostDialogs';
import { useTexts } from '../texts';
import type { FileChange } from '../../types';
import { fileApi } from './fileApi';
import { useFileIcons } from './icons';

/**
 * Git by hand, next to the agent's own git: branches, pull and push, the changes with their diffs, commit, history,
 * and everything needed to get out of a stopped merge or rebase (keep one side, edit the file, continue or cancel).
 * The server runs git as the agent's user, so the saved access token and the author name are the same for both.
 */

interface GitFile { path: string; from?: string; index: string; worktree: string }
type Operation = 'merge' | 'rebase' | 'cherry-pick' | 'revert';
type Status =
  | { repo: false }
  | { repo: true; branch?: string; upstream?: string; ahead: number; behind: number; files: GitFile[]; identity: { name?: string; email?: string }; merging: boolean; operation?: Operation; stashes: number };
interface Branches { local: string[]; remote: string[] }
interface Commit { hash: string; author: string; when: string; subject: string }

/** Both sides changed it (a conflict to settle): git writes U, or AA / DD, in the status. */
const isConflict = (file: GitFile) => file.index === 'U' || file.worktree === 'U' || (file.index === 'A' && file.worktree === 'A') || (file.index === 'D' && file.worktree === 'D');

const letter = (file: GitFile) => {
  if (file.index === '?' && file.worktree === '?') return 'U';
  if (isConflict(file)) return '!';
  if (file.index === 'R' || file.worktree === 'R') return 'R';
  if (file.index === 'A' || file.worktree === 'A') return 'A';
  if (file.index === 'D' || file.worktree === 'D') return 'D';
  return 'M';
};

export function GitPanel({ project, bus, visible, onOpenFile }: { project: string; bus: EventTarget; visible: boolean; onOpenFile: (path: string) => void }) {
  const text = useTexts();
  const icon = useFileIcons();
  const base = `/api/projects/${encodeURIComponent(project)}/git`;
  const [status, setStatus] = useState<Status | undefined>();
  const [branches, setBranches] = useState<Branches>({ local: [], remote: [] });
  const [commits, setCommits] = useState<Commit[]>([]);
  const [newBranch, setNewBranch] = useState<string | undefined>();
  const [unchecked, setUnchecked] = useState<Set<string>>(new Set());
  const [message, setMessage] = useState('');
  const [suggesting, setSuggesting] = useState(false);
  const [busy, setBusy] = useState<string | undefined>();
  const [output, setOutput] = useState<{ ok: boolean; text: string } | undefined>();
  const [diff, setDiff] = useState<FileChange | undefined>();
  const [name, setName] = useState('');
  const [email, setEmail] = useState('');
  const timer = useRef<number | undefined>();

  const load = useCallback(async () => {
    try {
      const next = await api<Status>('GET', `${base}/status`);
      setStatus(next);
      if (!next.repo) return;
      setBranches(await api<Branches>('GET', `${base}/branches`));
      setCommits((await api<{ commits: Commit[] }>('GET', `${base}/log`)).commits);
    } catch (failure: any) {
      setOutput({ ok: false, text: failure?.message || String(failure) });
    }
  }, [base]);

  // On opening: show what is known, then ask the remote what is new (ahead/behind stay current).
  useEffect(() => {
    if (!visible) return;
    void load();
    void api('POST', `${base}/fetch`, {}).then(() => load(), () => undefined);
  }, [visible, load]);

  // The agent (or anything else) changes files: the list follows, a little later.
  useEffect(() => {
    const onFs = () => {
      if (!visible) return;
      window.clearTimeout(timer.current);
      timer.current = window.setTimeout(() => void load(), 800);
    };
    bus.addEventListener('fs-events', onFs);
    return () => bus.removeEventListener('fs-events', onFs);
  }, [bus, visible, load]);

  const run = async (label: string, work: () => Promise<{ output?: string } | void>) => {
    setBusy(label);
    setOutput(undefined);
    try {
      const result = await work();
      setOutput({ ok: true, text: (result && result.output) || 'OK' });
    } catch (failure: any) {
      setOutput({ ok: false, text: failure?.message || String(failure) });
    } finally {
      setBusy(undefined);
      void load();
      // Git may have rewritten files that are open in the editor.
      bus.dispatchEvent(new Event('files-changed'));
    }
  };
  const act = (action: string, body: Record<string, unknown> = {}, label = action) => run(label, () => api('POST', `${base}/${action}`, body));

  const files = status?.repo ? status.files : [];
  const operation = status?.repo ? status.operation : undefined;
  const conflicts = files.filter(isConflict);
  const changes = useMemo(() => files.filter((file) => !isConflict(file)), [files]);
  const chosen = useMemo(() => changes.filter((file) => !unchecked.has(file.path)), [changes, unchecked]);

  const showDiff = async (file: GitFile) => {
    if (letter(file) === 'D') {
      const old = await api<{ content: string }>('GET', `${base}/committed?path=${encodeURIComponent(file.path)}`);
      return setDiff({ filePath: file.path, oldContent: old.content, newContent: '', created: false });
    }
    const current = await fileApi.read(project, file.path).catch(() => undefined);
    if (!current || current.kind !== 'text') return onOpenFile(file.path);
    const old = await api<{ content: string }>('GET', `${base}/committed?path=${encodeURIComponent(file.from || file.path)}`);
    setDiff({ filePath: file.path, oldContent: old.content.replace(/\r\n/g, '\n'), newContent: current.content, created: letter(file) === 'U' || letter(file) === 'A' });
  };

  const commit = (push: boolean) => run(push ? 'commit-push' : 'commit', async () => {
    const all = chosen.length === files.length;
    const paths = all ? undefined : chosen.flatMap((file) => (file.from ? [file.from, file.path] : [file.path]));
    const result = await api<{ output: string }>('POST', `${base}/commit`, { message, paths, push });
    setMessage('');
    setUnchecked(new Set());
    return result;
  });

  // Asks the project's model for a message that describes the ticked files; the text can still be edited before commit.
  const suggest = async () => {
    setSuggesting(true);
    setOutput(undefined);
    try {
      const result = await api<{ message: string }>('POST', `${base}/suggest`, { paths: chosen.map((file) => file.path) });
      setMessage(result.message);
    } catch (failure: any) {
      setOutput({ ok: false, text: failure?.message || String(failure) });
    } finally {
      setSuggesting(false);
    }
  };

  if (!status) return <div className="gx-panel aw-muted gx-pad">{text('loading')}</div>;
  if (!status.repo) {
    return <div className="gx-panel gx-pad">
      <p className="aw-muted">{text('notRepo')}</p>
      <button className="btn btn-small" disabled={Boolean(busy)} onClick={() => void act('init')}>{text('gitInit')}</button>
      {output && <pre className={`gx-output${output.ok ? '' : ' gx-error'}`}>{output.text}</pre>}
    </div>;
  }

  const needsIdentity = !status.identity.name || !status.identity.email;
  const diverged = status.ahead > 0 && status.behind > 0;
  const detached = status.branch === 'HEAD';
  const label = (busyKey: string, idle: string) => (busy === busyKey ? text('gitBusy') : idle);
  const fileName = (file: GitFile) => <>
    {icon && <img className="fx-icon" src={icon(file.path.split('/').pop() || file.path, 'file')} alt="" draggable={false} />}
    <span className="gx-name">{file.path.split('/').pop()}</span>
    <span className="aw-muted aw-small gx-dir">{file.path.includes('/') ? file.path.slice(0, file.path.lastIndexOf('/')) : ''}</span>
  </>;

  return <div className="gx-panel">
    <div className="gx-branch">
      <span aria-hidden="true">⎇</span>
      <select className="gx-select" title={status.upstream || text('noUpstream')} aria-label={text('gitBranch')} value={detached ? '' : status.branch || ''} disabled={Boolean(busy) || Boolean(operation)}
        onChange={(event) => void act('switch', { name: event.target.value })}>
        {detached && <option value="">{text('noBranch')}</option>}
        {status.branch && !detached && !branches.local.includes(status.branch) && <option value={status.branch}>{status.branch}</option>}
        {branches.local.map((branch) => <option key={branch} value={branch}>{branch}</option>)}
        {branches.remote.length > 0 && <optgroup label={text('gitRemoteBranches')}>
          {branches.remote.map((branch) => <option key={branch} value={branch}>{branch}</option>)}
        </optgroup>}
      </select>
      <button className="btn btn-small btn-quiet" title={text('gitNewBranch')} disabled={Boolean(busy) || Boolean(operation)} onClick={() => setNewBranch(newBranch === undefined ? '' : undefined)}>＋</button>
      <button className="btn btn-small btn-quiet" title={text('refresh')} onClick={() => void load()}>↻</button>
    </div>
    {newBranch !== undefined && <form className="gx-row" onSubmit={(event) => { event.preventDefault(); void act('switch', { name: newBranch, create: true }).then(() => setNewBranch(undefined)); }}>
      <input autoFocus value={newBranch} onChange={(event) => setNewBranch(event.target.value)} placeholder={text('gitNewBranch')} />
      <button className="btn btn-small btn-primary" disabled={!newBranch.trim() || Boolean(busy)}>{text('gitCreate')}</button>
    </form>}
    <div className="gx-row gx-sync">
      {diverged
        ? <>
          <button className="btn btn-small" title={text('pullRebaseHint')} disabled={Boolean(busy) || Boolean(operation)} onClick={() => void act('pull', { rebase: true })}>{label('pull', `↓ ${text('pullRebase')}`)}</button>
          <button className="btn btn-small" title={text('pullMergeHint')} disabled={Boolean(busy) || Boolean(operation)} onClick={() => void act('pull', { merge: true }, 'pull-merge')}>{label('pull-merge', `↓ ${text('pullMerge')}`)}</button>
        </>
        : <button className="btn btn-small" disabled={Boolean(busy) || Boolean(operation)} onClick={() => void act('pull')}>{label('pull', `↓ ${text('pull')}${status.behind ? ` (${status.behind})` : ''}`)}</button>}
      <button className="btn btn-small" disabled={Boolean(busy) || Boolean(operation)} onClick={() => void act('push')}>{label('push', `↑ ${text('push')}${status.ahead ? ` (${status.ahead})` : ''}`)}</button>
      <span className="aw-grow" />
      {files.length > 0 && !operation && <button className="btn btn-small btn-quiet" title={text('gitStashHint')} disabled={Boolean(busy)} onClick={() => void act('stash')}>{label('stash', text('gitStash'))}</button>}
      {status.stashes > 0 && !operation && <button className="btn btn-small btn-quiet" title={text('gitStashHint')} disabled={Boolean(busy)} onClick={() => void act('stash-pop')}>{label('stash-pop', text('gitStashPop', { count: status.stashes }))}</button>}
    </div>
    {operation && <div className="gx-merge">
      <strong>{text('gitStopped', { operation })}</strong>
      <p>{conflicts.length ? text('gitStoppedConflicts', { count: conflicts.length }) : text('gitStoppedReady')}</p>
      <div className="gx-row-buttons">
        <button className="btn btn-small btn-primary" disabled={Boolean(busy) || conflicts.length > 0 || needsIdentity} onClick={() => void act('continue')}>{label('continue', operation === 'merge' ? text('mergeFinish') : text('gitContinue'))}</button>
        {operation !== 'merge' && <button className="btn btn-small" disabled={Boolean(busy)} onClick={() => { if (window.confirm(text('gitSkipConfirm'))) void act('skip'); }}>{text('gitSkip')}</button>}
        <button className="btn btn-small" disabled={Boolean(busy)} onClick={() => { if (window.confirm(text('gitAbortConfirm', { operation }))) void act('abort'); }}>{text('gitAbort')}</button>
      </div>
    </div>}
    {!operation && conflicts.length > 0 && <div className="gx-merge"><p>{text('gitStashConflicts')}</p></div>}
    {detached && !operation && <div className="gx-merge"><p>{text('gitDetached')}</p></div>}
    {needsIdentity && <form className="gx-identity" onSubmit={(event) => { event.preventDefault(); void run('identity', () => api('POST', `${base}/identity`, { name, email })); }}>
      <strong>{text('gitAuthor')}</strong>
      <span className="aw-muted aw-small">{text('gitAuthorHint')}</span>
      <input value={name} onChange={(event) => setName(event.target.value)} placeholder={text('gitName')} autoComplete="name" />
      <input value={email} onChange={(event) => setEmail(event.target.value)} placeholder={text('gitEmail')} autoComplete="email" type="email" />
      <button className="btn btn-small btn-primary" disabled={!name.trim() || !email.trim() || Boolean(busy)}>{text('save')}</button>
    </form>}
    <div className="gx-files">
      {conflicts.length > 0 && <>
        <div className="gx-section gx-error-text">{text('gitConflicts', { count: conflicts.length })}</div>
        {conflicts.map((file) => <div key={file.path} className="gx-conflict">
          <button className="gx-path" title={text('gitOpenConflict')} onClick={() => onOpenFile(file.path)}>{fileName(file)}</button>
          <div className="gx-row-buttons">
            <button className="btn btn-small" title={text('gitMineHint')} disabled={Boolean(busy)} onClick={() => void act('resolve', { path: file.path, side: 'mine' })}>{text('gitMine')}</button>
            <button className="btn btn-small" title={text('gitIncomingHint')} disabled={Boolean(busy)} onClick={() => void act('resolve', { path: file.path, side: 'incoming' })}>{text('gitIncoming')}</button>
            <button className="btn btn-small" onClick={() => onOpenFile(file.path)}>{text('gitEdit')}</button>
            <button className="btn btn-small" title={text('gitResolvedHint')} disabled={Boolean(busy)} onClick={() => void act('resolve', { path: file.path, side: 'edited' })}>✓ {text('gitResolved')}</button>
          </div>
        </div>)}
      </>}
      {changes.length === 0 ? (conflicts.length === 0 && <p className="aw-muted gx-pad">{text('noChanges')}</p>) : <>
        <label className="gx-file gx-all">
          <input type="checkbox" disabled={Boolean(operation)} checked={chosen.length === changes.length} onChange={(event) => setUnchecked(event.target.checked ? new Set() : new Set(changes.map((file) => file.path)))} />
          <span>{text('selectAll')}</span>
          <span className="aw-muted aw-small">{text('changesCount', { count: changes.length })}</span>
        </label>
        {changes.map((file) => <div key={file.path} className="gx-file">
          <input type="checkbox" disabled={Boolean(operation)} checked={!unchecked.has(file.path)} onChange={(event) => setUnchecked((current) => {
            const next = new Set(current);
            if (event.target.checked) next.delete(file.path);
            else next.add(file.path);
            return next;
          })} />
          <button className="gx-path" title={file.from ? `${file.from} → ${file.path}` : file.path} onClick={() => void showDiff(file)}>{fileName(file)}</button>
          {!operation && <button className="gx-discard" title={text('gitDiscard')} aria-label={`${text('gitDiscard')}: ${file.path}`} disabled={Boolean(busy)}
            onClick={() => { if (window.confirm(text(letter(file) === 'U' || letter(file) === 'A' ? 'gitDeleteConfirm' : 'gitDiscardConfirm', { file: file.path }))) void act('discard', { paths: file.from ? [file.from, file.path] : [file.path] }); }}>↶</button>}
          <span className={`gx-letter gx-${letter(file)}`}>{letter(file)}</span>
        </div>)}
      </>}
      {commits.length > 0 && <details className="gx-history">
        <summary className="gx-section">{text('gitHistory')}</summary>
        {commits.map((item, index) => <div key={item.hash} className="gx-log" title={`${item.hash} · ${item.author} · ${item.when}`}>
          <span className="gx-name">{item.subject}</span>
          <span className="aw-muted aw-small">{item.when}</span>
          {index === 0 && !operation && (status.ahead > 0 || !status.upstream) && commits.length > 1 && <button className="btn btn-small btn-quiet" disabled={Boolean(busy)}
            onClick={() => { if (window.confirm(text('gitUndoConfirm', { subject: item.subject }))) void act('undo-commit'); }}>{text('gitUndo')}</button>}
        </div>)}
      </details>}
    </div>
    {!operation && <div className="gx-commit">
      <textarea value={message} onChange={(event) => setMessage(event.target.value)} placeholder={text('commitMessage')} rows={3}
        onKeyDown={(event) => { if ((event.ctrlKey || event.metaKey) && event.key === 'Enter' && message.trim() && chosen.length) void commit(false); }} />
      <div className="gx-commit-actions">
        <button className="btn btn-small btn-quiet" title={text('gitSuggestHint')} disabled={chosen.length === 0 || suggesting || Boolean(busy)} onClick={() => void suggest()}>{suggesting ? text('gitBusy') : text('gitSuggest')}</button>
        <button className="btn btn-small btn-primary" disabled={!message.trim() || chosen.length === 0 || conflicts.length > 0 || Boolean(busy) || needsIdentity} onClick={() => void commit(false)}>{label('commit', text('commit'))}</button>
        <button className="btn btn-small" disabled={!message.trim() || chosen.length === 0 || conflicts.length > 0 || Boolean(busy) || needsIdentity} onClick={() => void commit(true)}>{label('commit-push', text('commitPush'))}</button>
      </div>
    </div>}
    {output && <div className={`gx-output${output.ok ? '' : ' gx-error'}`}>
      <button className="gx-close" title={text('gitDismiss')} aria-label={text('gitDismiss')} onClick={() => setOutput(undefined)}>×</button>
      <pre>{output.text}</pre>
      {!output.ok && output.text.includes('index.lock') && <button className="btn btn-small" title={text('gitUnlockHint')} onClick={() => void act('unlock')}>{text('gitUnlock')}</button>}
    </div>}
    {diff && <DiffDialog change={diff} onClose={() => setDiff(undefined)} />}
  </div>;
}
