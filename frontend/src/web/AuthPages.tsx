import { useState } from 'react';
import { api } from './api';
import { useTexts } from './texts';

/** First start (one-time password, then the account) and sign-in. */

function InsecureNotice({ insecureHttp }: { insecureHttp?: boolean }) {
  const text = useTexts();
  const local = /^(localhost|127\.0\.0\.1|\[::1\])$/.test(location.hostname);
  if (location.protocol === 'https:' || local || insecureHttp) return null;
  return <p className="aw-warning">{text('insecureWarning')}</p>;
}

function useSubmit(): [boolean, string, (work: () => Promise<void>) => Promise<void>] {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const run = async (work: () => Promise<void>) => {
    setBusy(true);
    setError('');
    try {
      await work();
    } catch (failure: any) {
      setError(failure?.message || String(failure));
    } finally {
      setBusy(false);
    }
  };
  return [busy, error, run];
}

export function FirstRunPage({ insecureHttp, onDone }: { insecureHttp?: boolean; onDone: () => void }) {
  const text = useTexts();
  const [step, setStep] = useState<'code' | 'account'>('code');
  const [code, setCode] = useState('');
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [repeat, setRepeat] = useState('');
  const [busy, error, run] = useSubmit();

  if (step === 'code') {
    return <div className="aw-page"><form className="aw-card" onSubmit={(event) => { event.preventDefault(); void run(async () => { await api('POST', '/api/auth/first-run', { password: code }); setStep('account'); }); }}>
      <h1>{text('firstRunTitle')}</h1>
      <p className="aw-muted">{text('firstRunIntro')}</p>
      <InsecureNotice insecureHttp={insecureHttp} />
      <label>{text('oneTimePassword')}<input autoFocus value={code} onChange={(event) => setCode(event.target.value)} autoComplete="one-time-code" spellCheck={false} className="aw-code" placeholder="XXXX-XXXX-XXXX-XXXX-XXXX" /></label>
      {error && <p className="aw-error">{error}</p>}
      <button className="btn btn-primary aw-submit" disabled={busy || !code.trim()}>{text('continue')}</button>
    </form></div>;
  }
  return <div className="aw-page"><form className="aw-card" onSubmit={(event) => {
    event.preventDefault();
    void run(async () => {
      if (password !== repeat) throw new Error(text('passwordsDiffer'));
      await api('POST', '/api/auth/setup', { username, password });
      onDone();
    });
  }}>
    <h1>{text('createAccountTitle')}</h1>
    <p className="aw-muted">{text('createAccountIntro')}</p>
    <label>{text('username')}<input autoFocus value={username} onChange={(event) => setUsername(event.target.value.toLowerCase())} autoComplete="username" spellCheck={false} /></label>
    <label>{text('password')}<input type="password" value={password} onChange={(event) => setPassword(event.target.value)} autoComplete="new-password" /></label>
    <label>{text('confirmPassword')}<input type="password" value={repeat} onChange={(event) => setRepeat(event.target.value)} autoComplete="new-password" /></label>
    <p className="aw-muted aw-small">{text('passwordHint')}</p>
    {error && <p className="aw-error">{error}</p>}
    <button className="btn btn-primary aw-submit" disabled={busy || !username || password.length < 12}>{text('createAccount')}</button>
  </form></div>;
}

export function LoginPage({ insecureHttp, onDone }: { insecureHttp?: boolean; onDone: () => void }) {
  const text = useTexts();
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [remember, setRemember] = useState(true);
  const [busy, error, run] = useSubmit();
  return <div className="aw-page"><form className="aw-card" onSubmit={(event) => {
    event.preventDefault();
    void run(async () => {
      await api('POST', '/api/auth/login', { username, password, remember });
      onDone();
    });
  }}>
    <h1>{text('signInTitle')}</h1>
    <InsecureNotice insecureHttp={insecureHttp} />
    <label>{text('username')}<input autoFocus value={username} onChange={(event) => setUsername(event.target.value)} autoComplete="username" spellCheck={false} /></label>
    <label>{text('password')}<input type="password" value={password} onChange={(event) => setPassword(event.target.value)} autoComplete="current-password" /></label>
    <label className="aw-check"><input type="checkbox" checked={remember} onChange={(event) => setRemember(event.target.checked)} />{text('remember')}</label>
    {error && <p className="aw-error">{error}</p>}
    <button className="btn btn-primary aw-submit" disabled={busy || !username || !password}>{text('signIn')}</button>
  </form></div>;
}

export function ChangePasswordDialog({ onClose }: { onClose: () => void }) {
  const text = useTexts();
  const [current, setCurrent] = useState('');
  const [next, setNext] = useState('');
  const [repeat, setRepeat] = useState('');
  const [done, setDone] = useState(false);
  const [busy, error, run] = useSubmit();
  return <div className="aw-overlay" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
    <form className="aw-card aw-dialog" onSubmit={(event) => {
      event.preventDefault();
      void run(async () => {
        if (next !== repeat) throw new Error(text('passwordsDiffer'));
        await api('POST', '/api/auth/password', { current, next });
        setDone(true);
      });
    }}>
      <h2>{text('changePassword')}</h2>
      {done ? <p>{text('passwordChanged')}</p> : <>
        <label>{text('currentPassword')}<input type="password" autoFocus value={current} onChange={(event) => setCurrent(event.target.value)} autoComplete="current-password" /></label>
        <label>{text('newPassword')}<input type="password" value={next} onChange={(event) => setNext(event.target.value)} autoComplete="new-password" /></label>
        <label>{text('confirmPassword')}<input type="password" value={repeat} onChange={(event) => setRepeat(event.target.value)} autoComplete="new-password" /></label>
        <p className="aw-muted aw-small">{text('passwordHint')}</p>
        {error && <p className="aw-error">{error}</p>}
      </>}
      <div className="aw-actions">
        <button type="button" className="btn" onClick={onClose}>{done ? text('close') : text('cancel')}</button>
        {!done && <button className="btn btn-primary" disabled={busy || !current || next.length < 12}>{text('save')}</button>}
      </div>
    </form>
  </div>;
}
