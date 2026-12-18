import { useEffect, useState } from 'react';
import { createRoot } from 'react-dom/client';
import { applyThemeToRoot, I18nProvider, ThemeMode } from '../webview/i18n';
import '../webview/styles.css';
import './web.css';
import { api, AuthState, onSignedOut, ProjectRow, refreshSession } from './api';
import { FirstRunPage, LoginPage } from './AuthPages';
import { ProjectsPage } from './ProjectsPage';
import { TopBar, WebShell } from './WebShell';

/**
 * Entry of the web UI served by the self-hosted server: first-run setup, sign-in, the project list, and a project
 * (the shared chat UI over WebSocket). The project comes from ?project=<folder name>.
 */

function storedTheme(): ThemeMode {
  try {
    const value = JSON.parse(localStorage.getItem('arzeno-theme') || '"system"');
    return value === 'light' || value === 'dark' ? value : 'system';
  } catch {
    return 'system';
  }
}

function Boot() {
  const [state, setState] = useState<AuthState | undefined>();
  const [error, setError] = useState('');
  const [projectOk, setProjectOk] = useState(false);
  const project = new URLSearchParams(location.search).get('project') || '';

  const load = async () => {
    try {
      let current = await api<AuthState>('GET', '/api/auth/state');
      if (!current.setupRequired && !current.authenticated && await refreshSession() === 'ok') current = await api<AuthState>('GET', '/api/auth/state');
      if (current.authenticated && project) {
        const { projects } = await api<{ projects: ProjectRow[] }>('GET', '/api/projects');
        if (!projects.some((item) => item.name === project)) {
          location.replace('/');
          return;
        }
        setProjectOk(true);
      }
      setState(current);
    } catch (failure: any) {
      setError(failure?.message || String(failure));
    }
  };

  useEffect(() => {
    onSignedOut(() => setState((current) => current ? { ...current, authenticated: false } : current));
    void load();
  }, []);

  if (error) return <div className="aw-page"><div className="aw-card"><p className="aw-error">{error}</p><button className="btn" onClick={() => location.reload()}>↻</button></div></div>;
  if (!state) return <div className="aw-page" />;
  if (state.setupRequired) return <FirstRunPage insecureHttp={state.insecureHttp} onDone={() => location.replace('/')} />;
  if (!state.authenticated) return <LoginPage insecureHttp={state.insecureHttp} onDone={() => location.reload()} />;
  if (!project || !projectOk) return <ProjectsPage header={<TopBar username={state.username} />} />;
  return <WebShell project={project} username={state.username} onSignedOut={() => setState({ ...state, authenticated: false })} />;
}

applyThemeToRoot(storedTheme());
const container = document.getElementById('root');
if (container) {
  createRoot(container).render(<I18nProvider><Boot /></I18nProvider>);
}
