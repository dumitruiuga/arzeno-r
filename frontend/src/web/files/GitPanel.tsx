import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { api } from '../api';
import { DiffDialog } from '../HostDialogs';
import { useTexts } from '../texts';
import type { FileChange } from '../../types';
import { fileApi } from './fileApi';
import { useFileIcons } from './icons';

/**
 * Git by hand, next to the agent's own git: the changes in the project, the diff of each file against the last
 * commit, commit (all or the ticked files), pull (fast-forward only) and push. The server runs git as the agent's
 * user, so the saved access token and the author name are the same for both.
 */

interface GitFile { path: string; from?: string; index: string; worktree: string }
type Status =
  | { repo: false }
  | { repo: true; branch?: string; upstream?: string; ahead: number; behind: number; files: GitFile[]; identity: { name?: string; email?: string }; merging: boolean };

/** Both sides changed it (a conflict to fix by hand): git writes U, or AA / DD, in the status. */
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
      setStatus(await api<Status>('GET', `${base}/status`));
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
    }
  };

  const files = status?.repo ? status.files : [];
  const merging = status?.repo ? status.merging : false;
  const chosen = useMemo(() => files.filter((file) => !unchecked.has(file.path)), [files, unchecked]);

  const showDiff = async (file: GitFile) => {
    // A conflicted file is for editing by hand, not for a diff.
    if (isConflict(file)) return onOpenFile(file.path);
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
    // A merge is one commit with every file in it: ticking does not apply.
    const all = merging || chosen.length === files.length;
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
      <button className="btn btn-small" disabled={Boolean(busy)} onClick={() => run('init', () => api('POST', `${base}/init`, {}))}>{text('gitInit')}</button>
      {output && <pre className={`gx-output${output.ok ? '' : ' gx-error'}`}>{output.text}</pre>}
    </div>;
  }

  const needsIdentity = !status.identity.name || !status.identity.email;
  const conflicts = files.filter(isConflict);
  return <div className="gx-panel">
    <div className="gx-branch">
      <span className="gx-branch-name" title={status.upstream || text('noUpstream')}>⎇ {status.branch || text('noBranch')}</span>
      {status.ahead > 0 && <span className="aw-badge">↑{status.ahead}</span>}
      {status.behind > 0 && <span className="aw-badge">↓{status.behind}</span>}
      <span className="aw-grow" />
      <button className="btn btn-small btn-quiet" title={text('refresh')} onClick={() => void load()}>↻</button>
      {status.ahead > 0 && status.behind > 0
        ? <>
          <button className="btn btn-small" title={text('pullRebaseHint')} disabled={Boolean(busy) || merging} onClick={() => run('pull', () => api('POST', `${base}/pull`, { rebase: true }))}>{busy === 'pull' ? text('gitBusy') : text('pullRebase')}</button>
          <button className="btn btn-small" title={text('pullMergeHint')} disabled={Boolean(busy) || merging} onClick={() => run('pull-merge', () => api('POST', `${base}/pull`, { merge: true }))}>{busy === 'pull-merge' ? text('gitBusy') : text('pullMerge')}</button>
        </>
        : <button className="btn btn-small" disabled={Boolean(busy)} onClick={() => run('pull', () => api('POST', `${base}/pull`, {}))}>{busy === 'pull' ? text('gitBusy') : text('pull')}</button>}
      <button className="btn btn-small" disabled={Boolean(busy)} onClick={() => run('push', () => api('POST', `${base}/push`, {}))}>{busy === 'push' ? text('gitBusy') : text('push')}</button>
    </div>
    {merging && <div className="gx-merge">
      <p>{text('mergeInProgress', { count: conflicts.length })}</p>
      <button className="btn btn-small" disabled={Boolean(busy)} onClick={() => { if (window.confirm(text('mergeAbortConfirm'))) void run('merge-abort', () => api('POST', `${base}/merge-abort`, {})); }}>{text('mergeAbort')}</button>
    </div>}
    {needsIdentity && <form className="gx-identity" onSubmit={(event) => { event.preventDefault(); void run('identity', () => api('POST', `${base}/identity`, { name, email })); }}>
      <strong>{text('gitAuthor')}</strong>
      <span className="aw-muted aw-small">{text('gitAuthorHint')}</span>
      <input value={name} onChange={(event) => setName(event.target.value)} placeholder={text('gitName')} autoComplete="name" />
      <input value={email} onChange={(event) => setEmail(event.target.value)} placeholder={text('gitEmail')} autoComplete="email" type="email" />
      <button className="btn btn-small btn-primary" disabled={!name.trim() || !email.trim() || Boolean(busy)}>{text('save')}</button>
    </form>}
    <div className="gx-files">
      {files.length === 0 ? <p className="aw-muted gx-pad">{text('noChanges')}</p> : <>
        <label className="gx-file gx-all">
          <input type="checkbox" checked={unchecked.size === 0} onChange={(event) => setUnchecked(event.target.checked ? new Set() : new Set(files.map((file) => file.path)))} />
          <span>{text('selectAll')}</span>
          <span className="aw-muted aw-small">{text('changesCount', { count: files.length })}</span>
        </label>
        {files.map((file) => <div key={file.path} className="gx-file">
          <input type="checkbox" checked={!unchecked.has(file.path)} onChange={(event) => setUnchecked((current) => {
            const next = new Set(current);
            if (event.target.checked) next.delete(file.path);
            else next.add(file.path);
            return next;
          })} />
          <button className="gx-path" title={file.from ? `${file.from} → ${file.path}` : file.path} onClick={() => void showDiff(file)}>
            {icon && <img className="fx-icon" src={icon(file.path.split('/').pop() || file.path, 'file')} alt="" draggable={false} />}
            <span className="gx-name">{file.path.split('/').pop()}</span>
            <span className="aw-muted aw-small gx-dir">{file.path.includes('/') ? file.path.slice(0, file.path.lastIndexOf('/')) : ''}</span>
          </button>
          <span className={`gx-letter gx-${letter(file)}`}>{letter(file)}</span>
        </div>)}
      </>}
    </div>
    <div className="gx-commit">
      <textarea value={message} onChange={(event) => setMessage(event.target.value)} placeholder={text('commitMessage')} rows={3}
        onKeyDown={(event) => { if ((event.ctrlKey || event.metaKey) && event.key === 'Enter' && message.trim() && chosen.length) void commit(false); }} />
      <div className="gx-commit-actions">
        <button className="btn btn-small btn-quiet" title={text('gitSuggestHint')} disabled={chosen.length === 0 || suggesting || Boolean(busy)} onClick={() => void suggest()}>{suggesting ? text('gitBusy') : text('gitSuggest')}</button>
        <button className="btn btn-small btn-primary" disabled={(!message.trim() && !merging) || (chosen.length === 0 && !merging) || Boolean(busy) || needsIdentity} onClick={() => void commit(false)}>{busy === 'commit' ? text('gitBusy') : merging ? text('mergeFinish') : text('commit')}</button>
        <button className="btn btn-small" disabled={(!message.trim() && !merging) || (chosen.length === 0 && !merging) || Boolean(busy) || needsIdentity} onClick={() => void commit(true)}>{busy === 'commit-push' ? text('gitBusy') : text('commitPush')}</button>
      </div>
    </div>
    {output && <pre className={`gx-output${output.ok ? '' : ' gx-error'}`} onClick={() => setOutput(undefined)}>{output.text}</pre>}
    {diff && <DiffDialog change={diff} onClose={() => setDiff(undefined)} />}
  </div>;
}
