import { createRoot } from 'react-dom/client';
import { App } from './App';
import { I18nProvider } from './i18n';
import './styles.css';

declare const acquireVsCodeApi: () => any;
const vscode = acquireVsCodeApi();

const container = document.getElementById('root');
if (container) {
  const root = createRoot(container);
  root.render(
    <I18nProvider>
      <App
        onMessage={(msg) => vscode.postMessage(msg)}
      />
    </I18nProvider>
  );
  vscode.postMessage({ type: 'webview-ready' });
}
