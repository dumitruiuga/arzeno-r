import React, { useEffect, useRef, useState } from 'react';
import { IconChevronDown } from './Icons';

export interface ModeOption {
  id: string;
  name: string;
  description: string;
}

/**
 * The mode picker: a list where every entry has a small ⓘ button that opens a popup with what that mode does.
 * (A native <select> cannot hold a button per option, which is why this is a custom list.)
 */
export function ModeMenu({ value, label, main, specialists, specialistsLabel, onChange }: {
  value: string;
  label: string;
  main: ModeOption[];
  specialists: ModeOption[];
  specialistsLabel: string;
  onChange: (id: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const [info, setInfo] = useState<string | undefined>();
  const root = useRef<HTMLDivElement>(null);
  const current = [...main, ...specialists].find((option) => option.id === value);

  useEffect(() => {
    if (!open) return;
    const onDown = (event: MouseEvent) => { if (!root.current?.contains(event.target as Node)) { setOpen(false); setInfo(undefined); } };
    const onKey = (event: KeyboardEvent) => { if (event.key === 'Escape') { setOpen(false); setInfo(undefined); } };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey);
    return () => { document.removeEventListener('mousedown', onDown); document.removeEventListener('keydown', onKey); };
  }, [open]);

  const row = (option: ModeOption) => (
    <li key={option.id} className={`mode-row${option.id === value ? ' mode-row-on' : ''}`} role="option" aria-selected={option.id === value}>
      <button type="button" className="mode-pick" onClick={() => { onChange(option.id); setOpen(false); setInfo(undefined); }}>{option.name}</button>
      <button type="button" className="mode-info" aria-label={`${option.name}: ${option.description}`} aria-expanded={info === option.id}
        onMouseEnter={() => setInfo(option.id)} onMouseLeave={() => setInfo((shown) => (shown === option.id ? undefined : shown))}
        onFocus={() => setInfo(option.id)} onBlur={() => setInfo((shown) => (shown === option.id ? undefined : shown))}
        onClick={(event) => { event.stopPropagation(); setInfo((shown) => (shown === option.id ? undefined : option.id)); }}>
        <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" aria-hidden="true"><circle cx="8" cy="8" r="6.2" /><path d="M8 7.2v3.6" /><circle cx="8" cy="5.1" r=".5" fill="currentColor" /></svg>
      </button>
      {info === option.id && <div className="mode-popup" role="tooltip">{option.description}</div>}
    </li>
  );

  return (
    <div className="mode-menu" ref={root}>
      <button type="button" className="pill-select mode-trigger" aria-label={label} title={label} aria-haspopup="listbox" aria-expanded={open}
        onClick={() => { setOpen(!open); setInfo(undefined); }}>
        <span>{current?.name || value}</span>
        <IconChevronDown size={12} />
      </button>
      {open && <ul className="mode-list" role="listbox" aria-label={label}>
        {main.map(row)}
        {specialists.length > 0 && <li className="mode-group" aria-hidden="true">{specialistsLabel}</li>}
        {specialists.map(row)}
      </ul>}
    </div>
  );
}
