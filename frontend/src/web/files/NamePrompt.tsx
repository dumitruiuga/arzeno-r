import React, { useState } from 'react';
import { useTexts } from '../texts';

/** Asks for the name of a file or folder; `nested` also takes a path of new folders (a/b/c.ts). */
export function NamePrompt({ title, initial, nested, submit, onClose }: { title: string; initial: string; nested?: boolean; submit: (value: string) => Promise<void>; onClose: () => void }) {
  const text = useTexts();
  const [value, setValue] = useState(initial);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  return <div className="aw-overlay" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }} onKeyDown={(event) => { event.stopPropagation(); if (event.key === 'Escape') onClose(); }}>
    <form className="aw-card aw-dialog" onSubmit={async (event) => {
      event.preventDefault();
      const name = value.trim().replace(/\\/g, '/');
      const parts = name.split('/');
      if ((!nested && parts.length > 1) || parts.some((part) => !part.trim() || part === '.' || part === '..')) return setError(text(nested ? 'invalidPath' : 'invalidName'));
      setBusy(true);
      try {
        await submit(name);
        onClose();
      } catch (failure: any) {
        setError(failure?.message || String(failure));
      } finally {
        setBusy(false);
      }
    }}>
      <h2>{title}</h2>
      <input autoFocus value={value} onChange={(event) => setValue(event.target.value)} spellCheck={false} aria-label={title} placeholder={nested ? 'src/app.ts' : undefined}
        onFocus={(event) => {
          // The name without its extension, which rarely changes.
          const dot = event.target.value.lastIndexOf('.');
          event.target.setSelectionRange(0, dot > 0 ? dot : event.target.value.length);
        }} />
      {error && <p className="aw-error">{error}</p>}
      <div className="aw-actions">
        <button type="button" className="btn" onClick={onClose}>{text('cancel')}</button>
        <button className="btn btn-primary" disabled={busy || !value.trim()}>{text('ok')}</button>
      </div>
    </form>
  </div>;
}
