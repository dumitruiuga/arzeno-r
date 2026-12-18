import * as vscode from 'vscode';
import { ServerProcess, workspaceProjectName } from './server';

/**
 * Arzeno-R: the Arzeno chat in the sidebar, served by the Rust server. The extension is a thin shell: it starts the server
 * (a child process that listens on this machine only, showing the open folder as its single project), signs the webview in
 * with a secret only the two of them know, and frames the server's own page. The agent itself runs in the server.
 */
export function activate(context: vscode.ExtensionContext): void {
  const output = vscode.window.createOutputChannel('Arzeno-R');
  const server = new ServerProcess(context, output);
  context.subscriptions.push(output, { dispose: () => server.stop() });

  const view = new ChatView(context, server);
  context.subscriptions.push(
    vscode.window.registerWebviewViewProvider('arzenoR.chat', view, { webviewOptions: { retainContextWhenHidden: true } }),
    vscode.commands.registerCommand('arzenoR.openChat', () => vscode.commands.executeCommand('workbench.view.extension.arzeno-r')),
    vscode.commands.registerCommand('arzenoR.openInBrowser', async () => {
      try {
        const url = await server.loginUrl();
        await vscode.env.openExternal(await vscode.env.asExternalUri(vscode.Uri.parse(url)));
      } catch (error) {
        void vscode.window.showErrorMessage(`Arzeno-R: ${message(error)}`);
      }
    }),
    vscode.commands.registerCommand('arzenoR.restartServer', async () => {
      await server.restart();
      view.reload();
    }),
    vscode.commands.registerCommand('arzenoR.showLog', () => output.show()),
    vscode.workspace.onDidChangeWorkspaceFolders(async () => {
      // The server shows one folder: it follows the first one the editor has open.
      await server.restart();
      view.reload();
    })
  );
  // For tests and demos: opens the chat as soon as the editor is up.
  if (process.env.ARZENO_R_AUTOOPEN) setTimeout(() => void vscode.commands.executeCommand('arzenoR.openChat'), 1500);
}

export function deactivate(): void {
  // The server is stopped by the disposable registered in activate().
}

const message = (error: unknown): string => (error instanceof Error ? error.message : String(error));

class ChatView implements vscode.WebviewViewProvider {
  private current?: vscode.WebviewView;

  constructor(private readonly context: vscode.ExtensionContext, private readonly server: ServerProcess) {}

  resolveWebviewView(view: vscode.WebviewView): void {
    this.current = view;
    view.onDidDispose(() => { if (this.current === view) this.current = undefined; });
    void this.render();
  }

  reload(): void {
    void this.render();
  }

  private async render(): Promise<void> {
    const view = this.current;
    if (!view) return;
    const folder = vscode.workspace.workspaceFolders?.[0];
    if (!folder) {
      view.webview.options = { enableScripts: true };
      view.webview.html = page('Open a folder', 'Arzeno-R works on the folder you have open. Open one (File > Open Folder), then open this view again.');
      return;
    }
    view.webview.options = { enableScripts: true };
    this.server.note('the view is being rendered');
    view.webview.html = page('Starting Arzeno-R...', `Starting the server for ${workspaceProjectName(folder.uri.fsPath)}`);
    try {
      const url = await this.server.loginUrl();
      const port = new URL(url).port;
      // Port mapping: when the editor runs on a remote machine (SSH, WSL, a container) the server is there, not here.
      view.webview.options = { enableScripts: true, portMapping: [{ webviewPort: Number(port), extensionHostPort: Number(port) }] };
      const external = (await vscode.env.asExternalUri(vscode.Uri.parse(url))).toString(true);
      const origin = new URL(external).origin;
      this.server.note(`the view loads ${external.replace(/token=[^&]+/, 'token=...')}`);
      view.webview.html = `<!doctype html><html><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; frame-src ${origin}; style-src 'unsafe-inline';">
<style>html,body{height:100%;margin:0;padding:0;overflow:hidden;background:var(--vscode-sideBar-background)}iframe{border:0;width:100%;height:100%;display:block}</style>
</head><body><iframe src="${external.replace(/"/g, '&quot;')}" title="Arzeno-R"></iframe></body></html>`;
    } catch (error) {
      view.webview.html = page('Arzeno-R could not start', message(error));
    }
  }
}

function page(title: string, text: string): string {
  const escape = (value: string) => value.replace(/[&<>]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;' }[c] as string));
  return `<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline';">
<style>body{font-family:var(--vscode-font-family);color:var(--vscode-foreground);padding:16px;line-height:1.5}h3{margin:0 0 8px}</style></head>
<body><h3>${escape(title)}</h3><p>${escape(text)}</p><p>Run <b>Arzeno-R: Show the Server Log</b> for details.</p></body></html>`;
}
