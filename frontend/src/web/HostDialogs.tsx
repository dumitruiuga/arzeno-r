import React, { useEffect, useMemo, useState } from 'react';
import type { DirEntry, HostDialog, ServerToUi } from '../server/protocol';
import type { FileChange } from '../types';
import { diffLines } from '../webview/diff';
import { useTexts } from './texts';

/** In-page replacements for the desktop app's native dialogs. Answers go back with host-dialog-answer. */

export interface PendingDialog { id: string; project: string; dialog: HostDialog }

export interface DialogProps {
  pending: PendingDialog;
  currentProject: string;
  answer: (id: string, result: unknown) => void;
  listDir: (path: string) => Promise<Extract<ServerToUi, { type: 'list-dir-result' }>>;
}

export function HostDialogView({ pending, currentProject, answer, listDir }: DialogProps) {
  const text = useTexts();
  const { dialog, id } = pending;
  const cancel = () => answer(id, null);
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => { if (event.key === 'Escape') answer(id, dialog.kind === 'confirm' ? false : null); };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [id]);
  const origin = pending.project !== currentProject ? <p className="aw-badge aw-origin">{text('fromProject', { name: pending.project })}</p> : null;

  let body: React.ReactNode;
  if (dialog.kind === 'confirm') {
    body = <>
      {origin}
      <h2>{dialog.message}</h2>
      {dialog.detail && <pre className="aw-detail">{dialog.detail}</pre>}
      <div className="aw-actions">
        <button className="btn" onClick={() => answer(id, false)}>{text('cancel')}</button>
        <button className="btn btn-primary" autoFocus onClick={() => answer(id, true)}>{dialog.action}</button>
      </div>
    </>;
  } else if (dialog.kind === 'pick-items') {
    body = <PickItems dialog={dialog} origin={origin} onDone={(indices) => answer(id, indices)} onCancel={cancel} />;
  } else if (dialog.kind === 'input-text') {
    body = <InputText dialog={dialog} origin={origin} onDone={(value) => answer(id, value)} onCancel={cancel} />;
  } else {
    body = <PathPicker dialog={dialog} origin={origin} listDir={listDir} onDone={(paths) => answer(id, paths)} onCancel={cancel} />;
  }
  return <div className="aw-overlay"><div className="aw-card aw-dialog" role="dialog" aria-modal="true">{body}</div></div>;
}

function PickItems({ dialog, origin, onDone, onCancel }: { dialog: Extract<HostDialog, { kind: 'pick-items' }>; origin: React.ReactNode; onDone: (indices: number[]) => void; onCancel: () => void }) {
  const text = useTexts();
  const [chosen, setChosen] = useState<number[]>([]);
  return <>
    {origin}
    <h2>{dialog.title}</h2>
    {dialog.placeHolder && <p className="aw-muted">{dialog.placeHolder}</p>}
    <ul className="aw-pick-list">
      {dialog.items.map((item, index) => <li key={index}>
        {dialog.canPickMany
          ? <label className="aw-check"><input type="checkbox" checked={chosen.includes(index)} onChange={(event) => setChosen(event.target.checked ? [...chosen, index] : chosen.filter((value) => value !== index))} /><PickLabel item={item} /></label>
          : <button className="aw-pick" onClick={() => onDone([index])}><PickLabel item={item} /></button>}
      </li>)}
    </ul>
    <div className="aw-actions">
      <button className="btn" onClick={onCancel}>{text('cancel')}</button>
      {dialog.canPickMany && <button className="btn btn-primary" disabled={chosen.length === 0} onClick={() => onDone(chosen.sort((a, b) => a - b))}>{text('ok')}</button>}
    </div>
  </>;
}

function PickLabel({ item }: { item: { label: string; description?: string; detail?: string } }) {
  return <span className="aw-pick-label"><strong>{item.label}</strong>{item.description && <span className="aw-muted"> {item.description}</span>}{item.detail && <span className="aw-muted aw-small aw-block">{item.detail}</span>}</span>;
}

function InputText({ dialog, origin, onDone, onCancel }: { dialog: Extract<HostDialog, { kind: 'input-text' }>; origin: React.ReactNode; onDone: (value: string) => void; onCancel: () => void }) {
  const text = useTexts();
  const [value, setValue] = useState('');
  return <form onSubmit={(event) => { event.preventDefault(); onDone(value); }}>
    {origin}
    <h2>{dialog.title}</h2>
    <p className="aw-muted">{dialog.prompt}</p>
    <input autoFocus value={value} onChange={(event) => setValue(event.target.value)} />
    <div className="aw-actions">
      <button type="button" className="btn" onClick={onCancel}>{text('cancel')}</button>
      <button className="btn btn-primary">{text('ok')}</button>
    </div>
  </form>;
}

/** Browses the projects folder (the server refuses anything outside it) and returns root-relative paths. */
function PathPicker({ dialog, origin, listDir, onDone, onCancel }: { dialog: Extract<HostDialog, { kind: 'pick-paths' }>; origin: React.ReactNode; listDir: DialogProps['listDir']; onDone: (paths: string[]) => void; onCancel: () => void }) {
  const text = useTexts();
  const [folder, setFolder] = useState(dialog.start);
  const [entries, setEntries] = useState<DirEntry[] | undefined>();
  const [error, setError] = useState('');
  const [chosen, setChosen] = useState<string[]>([]);
  useEffect(() => {
    let live = true;
    setEntries(undefined);
    listDir(folder).then((result) => {
      if (!live) return;
      setEntries(result.entries);
      setError(result.error || '');
    });
    return () => { live = false; };
  }, [folder]);
  const join = (name: string) => (folder ? `${folder}/${name}` : name);
  const toggle = (target: string) => {
    if (!dialog.many) return setChosen([target]);
    setChosen(chosen.includes(target) ? chosen.filter((item) => item !== target) : [...chosen, target]);
  };
  const crumbs = folder ? folder.split('/') : [];
  return <>
    {origin}
    <h2>{dialog.title}</h2>
    <div className="aw-crumbs">
      <button className="btn btn-small btn-quiet" disabled={!folder} onClick={() => setFolder(crumbs.slice(0, -1).join('/'))}>↑ {text('up')}</button>
      <span className="aw-muted aw-small">/{folder}</span>
    </div>
    <ul className="aw-pick-list aw-files">
      {entries?.length === 0 && <li className="aw-muted">{text('emptyFolder')}</li>}
      {entries?.map((entry) => {
        const target = join(entry.name);
        const selectable = entry.dir ? dialog.folders : dialog.files;
        return <li key={entry.name} className={chosen.includes(target) ? 'aw-chosen' : ''}>
          <button className="aw-pick" onClick={() => (entry.dir ? setFolder(target) : selectable && toggle(target))} onDoubleClick={() => !entry.dir && selectable && onDone([target])}>
            <span className="aw-icon">{entry.dir ? '📁' : '📄'}</span>{entry.name}
          </button>
          {entry.dir && dialog.folders && <button className="btn btn-small btn-quiet" onClick={() => toggle(target)}>{chosen.includes(target) ? '✓' : text('select')}</button>}
        </li>;
      })}
    </ul>
    {error && <p className="aw-error">{error}</p>}
    <div className="aw-actions">
      {chosen.length > 0 && <span className="aw-muted aw-small aw-grow">{text('selected', { count: chosen.length })}</span>}
      <button className="btn" onClick={onCancel}>{text('cancel')}</button>
      {dialog.folders && !dialog.files && chosen.length === 0 && folder && <button className="btn" onClick={() => onDone([folder])}>{text('select')} /{folder}</button>}
      <button className="btn btn-primary" disabled={chosen.length === 0} onClick={() => onDone(chosen)}>{dialog.openLabel || text('ok')}</button>
    </div>
  </>;
}

export function DiffDialog({ change, onClose }: { change: FileChange; onClose: () => void }) {
  const text = useTexts();
  const lines = useMemo(() => diffLines(change.oldContent, change.newContent), [change]);
  return <div className="aw-overlay" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
    <div className="aw-card aw-dialog aw-wide">
      <h2>{change.filePath}</h2>
      <div className="aw-diff">
        {lines.map((line, index) => <div key={index} className={`aw-diff-row aw-diff-${line.type}`}>
          <span className="aw-diff-no">{(line.type === 'del' ? line.oldNo : line.newNo) ?? ''}</span>
          <span className="aw-diff-sign">{line.type === 'add' ? '+' : line.type === 'del' ? '−' : ' '}</span>
          <code>{line.text || ' '}</code>
        </div>)}
      </div>
      <div className="aw-actions"><button className="btn" autoFocus onClick={onClose}>{text('close')}</button></div>
    </div>
  </div>;
}
