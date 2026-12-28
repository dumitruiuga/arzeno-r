import React, { useEffect, useRef, useState } from 'react';
import type { BrowserInput, BrowserTabInfo, ServerToUi, UiToServer } from '../server/protocol';
import { useTexts } from './texts';

/**
 * The agent's browser, live: the server streams the active tab (JPEG frames) while this view is visible, and the
 * user's mouse, wheel, keyboard and paste go back to that tab. The agent can keep working in it at the same time,
 * so this is also how the user signs in somewhere, or clicks the element the agent asked for.
 */

type BrowserMessage = Extract<ServerToUi, { type: 'browser-state' | 'browser-frame' }>;

/** Keys that are not text: sent as key events (everything printable goes in as inserted text). */
const KEY_CODES: Record<string, number> = {
  Enter: 13, Tab: 9, Escape: 27, Backspace: 8, Delete: 46, ArrowUp: 38, ArrowDown: 40, ArrowLeft: 37, ArrowRight: 39,
  PageUp: 33, PageDown: 34, Home: 36, End: 35, Insert: 45, F5: 116
};

function modifiersOf(event: { altKey: boolean; ctrlKey: boolean; metaKey: boolean; shiftKey: boolean }): number {
  return (event.altKey ? 1 : 0) | (event.ctrlKey ? 2 : 0) | (event.metaKey ? 4 : 0) | (event.shiftKey ? 8 : 0);
}

function keyCodeOf(event: React.KeyboardEvent): number {
  if (KEY_CODES[event.key]) return KEY_CODES[event.key];
  if (event.key.length === 1) return event.key.toUpperCase().charCodeAt(0);
  return event.keyCode || 0;
}

export function BrowserView({ visible, bus, send, sendChat, onPicked }: {
  visible: boolean;
  bus: EventTarget;
  send: (message: UiToServer) => void;
  /** To the chat: start or cancel picking an element (the chat attaches it, as with its own pick button). */
  sendChat: (message: { type: 'browser-pick' | 'browser-pick-cancel' }) => void;
  /** An element was picked and attached to the chat. */
  onPicked: () => void;
}) {
  const text = useTexts();
  const [picking, setPicking] = useState(false);
  const [pickError, setPickError] = useState('');
  const [state, setState] = useState<{ open: boolean; starting?: boolean; error?: string; tabs: BrowserTabInfo[] }>({ open: false, tabs: [] });
  const [address, setAddress] = useState('');
  const [editingAddress, setEditingAddress] = useState(false);
  const [hasFrame, setHasFrame] = useState(false);
  const image = useRef<HTMLImageElement>(null);
  const surface = useRef<HTMLDivElement>(null);
  const keyboard = useRef<HTMLTextAreaElement>(null);
  const size = useRef({ width: 1280, height: 900 });
  const pending = useRef<string | undefined>();
  const frameScheduled = useRef(false);
  const lastMove = useRef(0);
  const pressed = useRef<'left' | 'middle' | 'right' | undefined>();
  const root = useRef<HTMLDivElement>(null);
  // Zoom and pan of the picture (the page keeps its own size); fullscreen; phone-sized page.
  const [view, setView] = useState({ zoom: 1, x: 0, y: 0 });
  const viewRef = useRef(view);
  viewRef.current = view;
  const [moveMode, setMoveMode] = useState(false);
  const [fullscreen, setFullscreen] = useState(false);
  const [phone, setPhone] = useState(false);
  const pointers = useRef(new Map<number, { x: number; y: number }>());
  const gesture = useRef<{ distance: number; cx: number; cy: number } | undefined>();
  const panning = useRef<{ x: number; y: number } | undefined>();

  const clampView = (zoom: number, x: number, y: number) => {
    const rect = surface.current?.getBoundingClientRect();
    const z = Math.min(6, Math.max(1, zoom));
    if (!rect) return { zoom: z, x, y };
    return { zoom: z, x: Math.min(0, Math.max(rect.width * (1 - z), x)), y: Math.min(0, Math.max(rect.height * (1 - z), y)) };
  };
  /** Zoom to `zoom`, keeping the point (px, py) of the surface where it is. */
  const zoomAt = (zoom: number, px: number, py: number) => {
    const current = viewRef.current;
    const z = Math.min(6, Math.max(1, zoom));
    setView(clampView(z, px - (px - current.x) * (z / current.zoom), py - (py - current.y) * (z / current.zoom)));
  };
  const zoomCenter = (factor: number) => {
    const rect = surface.current?.getBoundingClientRect();
    if (rect) zoomAt(viewRef.current.zoom * factor, rect.width / 2, rect.height / 2);
  };

  const toggleFullscreen = () => {
    const element = root.current;
    if (!element) return;
    if (document.fullscreenElement) { void document.exitFullscreen(); return; }
    if (fullscreen) { setFullscreen(false); return; }
    if (element.requestFullscreen) element.requestFullscreen().catch(() => setFullscreen(true));
    else setFullscreen(true); // iOS Safari cannot fullscreen an element: fill the window instead
  };
  useEffect(() => {
    const onChange = () => setFullscreen(Boolean(document.fullscreenElement));
    document.addEventListener('fullscreenchange', onChange);
    return () => document.removeEventListener('fullscreenchange', onChange);
  }, []);
  useEffect(() => { setView((current) => clampView(current.zoom, current.x, current.y)); }, [fullscreen]);

  const togglePhone = () => {
    const next = !phone;
    setPhone(next);
    setView({ zoom: 1, x: 0, y: 0 });
    send({ type: 'browser-viewport', mode: next ? 'phone' : 'desktop' });
  };

  // Watch while visible and the page is in front; the server stops streaming when no tab watches.
  useEffect(() => {
    if (!visible) return;
    const watch = () => send({ type: 'browser-watch', on: !document.hidden });
    watch();
    document.addEventListener('visibilitychange', watch);
    return () => {
      document.removeEventListener('visibilitychange', watch);
      send({ type: 'browser-watch', on: false });
    };
  }, [visible]);

  useEffect(() => {
    const onMessage = (event: Event) => {
      const message = (event as CustomEvent<BrowserMessage>).detail;
      if (message.type === 'browser-state') {
        setState({ open: message.open, starting: message.starting, error: message.error, tabs: message.tabs });
        const active = message.tabs.find((tab) => tab.active);
        if (active && !editingAddress) setAddress(active.url === 'about:blank' ? '' : active.url);
        return;
      }
      if (message.width && message.height) size.current = { width: message.width, height: message.height };
      // Only the newest frame is drawn, once per animation frame.
      pending.current = message.data;
      if (!frameScheduled.current) {
        frameScheduled.current = true;
        requestAnimationFrame(() => {
          frameScheduled.current = false;
          if (image.current && pending.current) image.current.src = `data:image/jpeg;base64,${pending.current}`;
          pending.current = undefined;
          setHasFrame(true);
        });
      }
    };
    bus.addEventListener('browser', onMessage);
    return () => bus.removeEventListener('browser', onMessage);
  }, [bus, editingAddress]);

  // The chat reports how the pick goes (also when it was started from the chat's own button).
  useEffect(() => {
    const onMessage = (event: MessageEvent) => {
      const message = event.data;
      if (message?.type !== 'browser-pick-state') return;
      setPicking(message.state === 'waiting');
      setPickError(message.state === 'error' ? message.message || '' : '');
      if (message.state === 'done') onPicked();
    };
    window.addEventListener('message', onMessage);
    return () => window.removeEventListener('message', onMessage);
  }, [onPicked]);

  const input = (event: BrowserInput) => send({ type: 'browser-input', event });

  /** Page coordinates (CSS pixels) of a point on the image, which is scaled to fit the view. */
  const pagePoint = (clientX: number, clientY: number) => {
    const rect = image.current!.getBoundingClientRect();
    const { width, height } = size.current;
    const scale = Math.min(rect.width / width, rect.height / height);
    const left = rect.left + (rect.width - width * scale) / 2;
    const top = rect.top + (rect.height - height * scale) / 2;
    return { x: (clientX - left) / scale, y: (clientY - top) / scale };
  };

  const buttonOf = (button: number) => (button === 1 ? 'middle' : button === 2 ? 'right' : 'left') as 'left' | 'middle' | 'right';

  const surfacePoint = (clientX: number, clientY: number) => {
    const rect = surface.current!.getBoundingClientRect();
    return { x: clientX - rect.left, y: clientY - rect.top };
  };
  /** Two fingers: pinch to zoom and drag to move, never a click in the page. Returns true while a gesture is going. */
  const trackGesture = (event: React.PointerEvent): boolean => {
    pointers.current.set(event.pointerId, { x: event.clientX, y: event.clientY });
    if (pointers.current.size < 2) return false;
    const [a, b] = [...pointers.current.values()];
    const distance = Math.hypot(a.x - b.x, a.y - b.y) || 1;
    const middle = surfacePoint((a.x + b.x) / 2, (a.y + b.y) / 2);
    const previous = gesture.current;
    gesture.current = { distance, cx: middle.x, cy: middle.y };
    if (previous) {
      const current = viewRef.current;
      const z = Math.min(6, Math.max(1, current.zoom * (distance / previous.distance)));
      const factor = z / current.zoom;
      setView(clampView(z, middle.x - (previous.cx - current.x) * factor, middle.y - (previous.cy - current.y) * factor));
    }
    return true;
  };
  const endPointer = (event: React.PointerEvent) => {
    pointers.current.delete(event.pointerId);
    if (pointers.current.size < 2) gesture.current = undefined;
  };

  const onPointerDown = (event: React.PointerEvent) => {
    if (!image.current) return;
    event.preventDefault();
    (event.target as Element).setPointerCapture?.(event.pointerId);
    if (trackGesture(event)) {
      if (pressed.current) { input({ kind: 'mouse', type: 'mouseReleased', ...pagePoint(event.clientX, event.clientY), button: pressed.current, clickCount: 1, modifiers: 0 }); pressed.current = undefined; }
      return;
    }
    if (moveMode) { panning.current = { x: event.clientX, y: event.clientY }; return; }
    surface.current?.focus({ preventScroll: true });
    (event.target as Element).setPointerCapture?.(event.pointerId);
    pressed.current = buttonOf(event.button);
    input({ kind: 'mouse', type: 'mousePressed', ...pagePoint(event.clientX, event.clientY), button: pressed.current, clickCount: event.detail || 1, modifiers: modifiersOf(event) });
  };
  const onPointerUp = (event: React.PointerEvent) => {
    const wasGesture = pointers.current.size >= 2;
    endPointer(event);
    if (panning.current) { panning.current = undefined; return; }
    if (!image.current || wasGesture || !pressed.current) return;
    input({ kind: 'mouse', type: 'mouseReleased', ...pagePoint(event.clientX, event.clientY), button: buttonOf(event.button), clickCount: event.detail || 1, modifiers: modifiersOf(event) });
    pressed.current = undefined;
  };
  const onPointerMove = (event: React.PointerEvent) => {
    if (!image.current) return;
    if (pointers.current.has(event.pointerId)) {
      pointers.current.set(event.pointerId, { x: event.clientX, y: event.clientY });
      if (pointers.current.size >= 2) { trackGesture(event); return; }
    }
    if (panning.current) {
      const current = viewRef.current;
      setView(clampView(current.zoom, current.x + event.clientX - panning.current.x, current.y + event.clientY - panning.current.y));
      panning.current = { x: event.clientX, y: event.clientY };
      return;
    }
    const now = performance.now();
    if (now - lastMove.current < 40) return;
    lastMove.current = now;
    input({ kind: 'mouse', type: 'mouseMoved', ...pagePoint(event.clientX, event.clientY), button: pressed.current || 'none', modifiers: modifiersOf(event) });
  };
  const onWheel = (event: React.WheelEvent) => {
    if (!image.current) return;
    if (event.ctrlKey) { // trackpad pinch or Ctrl + wheel: zoom the picture
      const point = surfacePoint(event.clientX, event.clientY);
      zoomAt(viewRef.current.zoom * Math.exp(-event.deltaY / 200), point.x, point.y);
      return;
    }
    input({ kind: 'mouse', type: 'mouseWheel', ...pagePoint(event.clientX, event.clientY), deltaX: event.deltaX, deltaY: event.deltaY, modifiers: modifiersOf(event) });
  };

  const onKey = (event: React.KeyboardEvent, type: 'keyDown' | 'keyUp') => {
    const shortcut = event.ctrlKey || event.metaKey || event.altKey;
    // Paste is handled by onPaste (the clipboard text goes in as typed text).
    if (shortcut && event.key.toLowerCase() === 'v') return;
    if (!shortcut && event.key.length === 1) {
      event.preventDefault();
      if (type === 'keyDown') input({ kind: 'text', text: event.key });
      return;
    }
    if (event.key === 'Dead' || event.key === 'Process' || event.key === 'Unidentified') return;
    event.preventDefault();
    input({ kind: 'key', type, key: event.key, code: event.code, keyCode: keyCodeOf(event), modifiers: modifiersOf(event) });
  };

  const onPaste = (event: React.ClipboardEvent) => {
    const pasted = event.clipboardData.getData('text/plain');
    if (!pasted) return;
    event.preventDefault();
    input({ kind: 'text', text: pasted });
  };

  /** Phones: a hidden text box brings up the on-screen keyboard; what it receives goes to the page. */
  const onMobileInput = (event: React.FormEvent<HTMLTextAreaElement>) => {
    const value = event.currentTarget.value;
    if (value) input({ kind: 'text', text: value });
    event.currentTarget.value = '';
  };

  const go = (event: React.FormEvent) => {
    event.preventDefault();
    setEditingAddress(false);
    if (address.trim()) send({ type: 'browser-nav', action: 'go', url: address.trim() });
  };

  const active = state.tabs.find((tab) => tab.active);
  return <div ref={root} className={`bx-view${fullscreen ? ' bx-full' : ''}`}>
    <form className="bx-bar" onSubmit={go}>
      <button type="button" className="btn btn-small btn-quiet" title={text('browserBack')} onClick={() => send({ type: 'browser-nav', action: 'back' })}>←</button>
      <button type="button" className="btn btn-small btn-quiet" title={text('browserForward')} onClick={() => send({ type: 'browser-nav', action: 'forward' })}>→</button>
      <button type="button" className="btn btn-small btn-quiet" title={text('browserReload')} onClick={() => send({ type: 'browser-nav', action: 'reload' })}>↻</button>
      <input className="bx-address" value={address} placeholder={text('browserAddress')} spellCheck={false}
        onFocus={(event) => { setEditingAddress(true); event.target.select(); }} onBlur={() => setEditingAddress(false)} onChange={(event) => setAddress(event.target.value)} />
      {state.tabs.length > 1 && <select className="bx-tabs" value={active?.id || ''} onChange={(event) => send({ type: 'browser-tab', id: event.target.value })}>
        {state.tabs.map((tab) => <option key={tab.id} value={tab.id}>{(tab.title || tab.url || '…').slice(0, 60)}</option>)}
      </select>}
      <button type="button" className={`btn btn-small ${picking ? 'btn-primary' : 'btn-quiet'}`} title={picking ? text('browserPickCancel') : text('browserPick')}
        onClick={() => { setPickError(''); sendChat({ type: picking ? 'browser-pick-cancel' : 'browser-pick' }); surface.current?.focus({ preventScroll: true }); }}>
        ⌖ <span className="bx-pick-label">{picking ? text('browserPickCancel') : text('browserPick')}</span>
      </button>
      <button type="button" className="btn btn-small btn-quiet" title={text('browserNewTab')} onClick={() => send({ type: 'browser-nav', action: 'new-tab' })}>＋</button>
      <button type="button" className="btn btn-small btn-quiet" title={text('browserZoomOut')} onClick={() => zoomCenter(1 / 1.4)}>−</button>
      <button type="button" className="btn btn-small btn-quiet bx-zoom" title={text('browserZoomReset')} onClick={() => setView({ zoom: 1, x: 0, y: 0 })}>{Math.round(view.zoom * 100)}%</button>
      <button type="button" className="btn btn-small btn-quiet" title={text('browserZoomIn')} onClick={() => zoomCenter(1.4)}>+</button>
      <button type="button" className={`btn btn-small ${moveMode ? 'btn-primary' : 'btn-quiet'}`} title={text('browserMove')} aria-pressed={moveMode} onClick={() => setMoveMode(!moveMode)}>✥</button>
      <button type="button" className={`btn btn-small ${phone ? 'btn-primary' : 'btn-quiet'}`} title={text('browserPhone')} aria-pressed={phone} onClick={togglePhone}>📱</button>
      <button type="button" className="btn btn-small btn-quiet" title={text('browserFullscreen')} onClick={toggleFullscreen}>{fullscreen ? '🗗' : '⛶'}</button>
      <button type="button" className="btn btn-small btn-quiet bx-keyboard" title={text('browserKeyboard')} onClick={() => keyboard.current?.focus()}>⌨</button>
    </form>
    {picking && <p className="aw-warning fx-banner">{text('browserPickHint')}</p>}
    {pickError && <p className="aw-error fx-banner" onClick={() => setPickError('')}>{pickError}</p>}
    {state.error && <p className="aw-error fx-banner">{state.error}</p>}
    <div ref={surface} className="bx-surface" tabIndex={0}
      onKeyDown={(event) => onKey(event, 'keyDown')} onKeyUp={(event) => onKey(event, 'keyUp')} onPaste={onPaste}
      onContextMenu={(event) => event.preventDefault()}>
      <div className="bx-zoomer" style={{ transform: `translate(${view.x}px, ${view.y}px) scale(${view.zoom})` }}>
        <img ref={image} className="bx-frame" alt="" draggable={false} style={{ visibility: hasFrame ? 'visible' : 'hidden', cursor: moveMode ? 'grab' : 'default' }}
          onPointerDown={onPointerDown} onPointerUp={onPointerUp} onPointerCancel={onPointerUp} onPointerMove={onPointerMove} onWheel={onWheel} />
      </div>
      {!hasFrame && <div className="bx-empty aw-muted">{state.starting || !state.open ? text('browserStarting') : text('browserWaiting')}</div>}
      <textarea ref={keyboard} className="bx-mobile-keys" aria-label={text('browserKeyboard')} autoCapitalize="off" autoCorrect="off" spellCheck={false}
        onInput={onMobileInput} onKeyDown={(event) => { if (event.key === 'Backspace' || event.key === 'Enter') onKey(event, 'keyDown'); }} onKeyUp={(event) => { if (event.key === 'Backspace' || event.key === 'Enter') onKey(event, 'keyUp'); }} />
    </div>
  </div>;
}
