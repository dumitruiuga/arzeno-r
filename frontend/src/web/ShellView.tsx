import React, { useEffect, useRef, useState } from 'react';
import type { ServerToUi, UiToServer } from '../server/protocol';
import { useTexts } from './texts';

type ShellMessage = Extract<ServerToUi, { type: 'shell-data' | 'shell-exit' }>;

const MAX_OUTPUT = 300000;

/**
 * A shell in the project folder for the person using the page (self-hosted servers): type a command, see what it
 * prints. It keeps its state between commands (cd, variables). It is not a full terminal: programs that take over
 * the screen (vim, top) or ask for a password do not work.
 */
export function ShellView({ visible, bus, send }: { visible: boolean; bus: EventTarget; send: (message: UiToServer) => void }) {
  const text = useTexts();
  const [output, setOutput] = useState('');
  const [running, setRunning] = useState(false);
  const [line, setLine] = useState('');
  const history = useRef<string[]>([]);
  const cursor = useRef(-1);
  const scroller = useRef<HTMLPreElement>(null);
  const input = useRef<HTMLInputElement>(null);
  const started = useRef(false);

  const append = (chunk: string) => setOutput((current) => {
    const next = current + chunk;
    return next.length > MAX_OUTPUT ? next.slice(next.length - MAX_OUTPUT / 2) : next;
  });

  useEffect(() => {
    const onMessage = (event: Event) => {
      const message = (event as CustomEvent<ShellMessage>).detail;
      if (message.type === 'shell-data') { append(message.data); return; }
      setRunning(false);
      started.current = false;
      append(`\n[${message.message || text('shellExited')}]\n`);
    };
    bus.addEventListener('shell', onMessage);
    return () => bus.removeEventListener('shell', onMessage);
  }, [bus]);

  const start = () => {
    if (started.current) return;
    started.current = true;
    setRunning(true);
    send({ type: 'shell-open' });
  };

  useEffect(() => {
    if (visible) { start(); input.current?.focus({ preventScroll: true }); }
  }, [visible]);

  useEffect(() => {
    const element = scroller.current;
    if (element) element.scrollTop = element.scrollHeight;
  }, [output]);

  const submit = (event: React.FormEvent) => {
    event.preventDefault();
    if (!running) start();
    append(`$ ${line}\n`);
    send({ type: 'shell-input', data: `${line}\n` });
    if (line.trim()) history.current = [...history.current.filter((item) => item !== line), line].slice(-200);
    cursor.current = -1;
    setLine('');
  };

  const onKey = (event: React.KeyboardEvent) => {
    if (event.ctrlKey && event.key.toLowerCase() === 'c' && !window.getSelection()?.toString()) { event.preventDefault(); send({ type: 'shell-interrupt' }); append('^C\n'); return; }
    if (event.key === 'ArrowUp' || event.key === 'ArrowDown') {
      const list = history.current;
      if (!list.length) return;
      event.preventDefault();
      cursor.current = event.key === 'ArrowUp' ? Math.min(list.length - 1, cursor.current + 1) : Math.max(-1, cursor.current - 1);
      setLine(cursor.current < 0 ? '' : list[list.length - 1 - cursor.current]);
    }
  };

  const restart = () => {
    send({ type: 'shell-close' });
    started.current = false;
    setOutput('');
    window.setTimeout(start, 150);
  };

  return <div className="sh-view" onClick={() => { if (!window.getSelection()?.toString()) input.current?.focus({ preventScroll: true }); }}>
    <div className="sh-bar">
      <span className={`sh-dot${running ? ' sh-dot-on' : ''}`} aria-hidden="true" />
      <span className="sh-title">{text('shellTitle')}</span>
      <span className="aw-grow" />
      <button type="button" className="btn btn-small btn-quiet" onClick={(event) => { event.stopPropagation(); send({ type: 'shell-interrupt' }); append('^C\n'); }} title={text('shellInterrupt')}>Ctrl-C</button>
      <button type="button" className="btn btn-small btn-quiet" onClick={(event) => { event.stopPropagation(); setOutput(''); }}>{text('shellClear')}</button>
      <button type="button" className="btn btn-small btn-quiet" onClick={(event) => { event.stopPropagation(); restart(); }}>{text('shellRestart')}</button>
    </div>
    <pre className="sh-output" ref={scroller} tabIndex={-1}>{output || text('shellHint')}</pre>
    <form className="sh-input" onSubmit={submit}>
      <span className="sh-prompt" aria-hidden="true">$</span>
      <input ref={input} value={line} onChange={(event) => setLine(event.target.value)} onKeyDown={onKey} aria-label={text('shellTitle')}
        autoCapitalize="off" autoCorrect="off" autoComplete="off" spellCheck={false} placeholder={text('shellPlaceholder')} />
    </form>
  </div>;
}
