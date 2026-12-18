import { ChildProcess, spawn } from 'child_process';
import * as crypto from 'crypto';
import * as fs from 'fs';
import * as net from 'net';
import * as path from 'path';
import * as vscode from 'vscode';

/** The name the server gives a folder as a project (the same rule as the server's own): letters, digits, `.`, `_`, `-`. */
export function workspaceProjectName(folder: string): string {
  const raw = path.basename(folder);
  const name = raw.replace(/[^A-Za-z0-9._-]/g, '-').replace(/^[._-]+/, '').slice(0, 64);
  return name || 'workspace';
}

const exe = process.platform === 'win32' ? '.exe' : '';

/** Where to find the server executable: the setting, the one shipped in this extension, or a build next to it (development). */
export function findServerBinary(extensionPath: string, configured: string): string | undefined {
  const candidates = [
    configured.trim(),
    path.join(extensionPath, 'bin', `arzeno${exe}`),
    path.join(extensionPath, '..', 'target', 'release', `arzeno${exe}`),
    path.join(extensionPath, '..', 'target', 'debug', `arzeno${exe}`)
  ].filter(Boolean);
  return candidates.find((candidate) => fs.existsSync(candidate));
}

function findWebRoot(extensionPath: string): string | undefined {
  return [path.join(extensionPath, 'web'), path.join(extensionPath, '..', 'web')].find((dir) => fs.existsSync(path.join(dir, 'index.html')));
}

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const probe = net.createServer();
    probe.once('error', reject);
    probe.listen(0, '127.0.0.1', () => {
      const { port } = probe.address() as net.AddressInfo;
      probe.close(() => resolve(port));
    });
  });
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

/**
 * The Rust server as a child process of the editor. It listens on 127.0.0.1 only, shows the open folder as its one project,
 * and accepts the random token generated here for the sign-in of the webview (nothing else gets in without a password).
 */
export class ServerProcess {
  private child?: ChildProcess;
  private starting?: Promise<{ port: number; token: string; folder: string }>;
  private logStream?: fs.WriteStream;

  constructor(private readonly context: vscode.ExtensionContext, private readonly output: vscode.OutputChannel) {}

  /** The address that signs the webview in and opens the project: started first if it is not running. */
  async loginUrl(): Promise<string> {
    const running = await this.ensure();
    return `http://127.0.0.1:${running.port}/local-login?token=${running.token}&project=${encodeURIComponent(workspaceProjectName(running.folder))}`;
  }

  private ensure(): Promise<{ port: number; token: string; folder: string }> {
    if (!this.starting) {
      this.starting = this.start().catch((error) => {
        this.starting = undefined;
        throw error;
      });
    }
    return this.starting;
  }

  private async start(): Promise<{ port: number; token: string; folder: string }> {
    const folder = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
    if (!folder) throw new Error('Open a folder first.');
    const settings = vscode.workspace.getConfiguration('arzenoR');
    const binary = findServerBinary(this.context.extensionPath, settings.get<string>('serverPath') || '');
    if (!binary) throw new Error('The Arzeno server executable was not found. Set "arzenoR.serverPath", or install the build of this extension made for your system.');
    const webRoot = findWebRoot(this.context.extensionPath);
    if (!webRoot) throw new Error('The Arzeno web interface (the "web" folder) was not found next to the extension.');
    const data = path.join(this.context.globalStorageUri.fsPath, 'server');
    fs.mkdirSync(path.join(data, 'projects'), { recursive: true });
    const port = settings.get<number>('serverPort') || (await freePort());
    const token = crypto.randomBytes(24).toString('hex');

    this.logStream = fs.createWriteStream(path.join(data, 'server.log'), { flags: 'a' });
    this.output.appendLine(`Starting ${binary} for ${folder} on 127.0.0.1:${port}`);
    const child = spawn(binary, [], {
      cwd: path.dirname(binary),
      windowsHide: true,
      env: {
        ...process.env,
        ARZENO_HOST: '127.0.0.1',
        ARZENO_PORT: String(port),
        ARZENO_DATA_DIR: path.join(data, 'data'),
        ARZENO_PROJECTS_ROOT: path.join(data, 'projects'),
        ARZENO_PROJECT_DIR: folder,
        ARZENO_WEB_ROOT: webRoot,
        ARZENO_EMBEDDED: '1',
        ARZENO_LOCAL_TOKEN: token
      }
    });
    this.child = child;
    const forward = (chunk: Buffer) => {
      const text = chunk.toString('utf8');
      this.logStream?.write(text);
      for (const line of text.split(/\r?\n/).filter(Boolean)) this.output.appendLine(line);
    };
    child.stdout?.on('data', forward);
    child.stderr?.on('data', forward);
    child.on('exit', (code, signal) => {
      this.output.appendLine(`The server stopped (${signal || `exit code ${code}`}).`);
      if (this.child === child) {
        this.child = undefined;
        this.starting = undefined;
      }
    });
    child.on('error', (error) => this.output.appendLine(`Could not run the server: ${error.message}`));

    const deadline = Date.now() + 20_000;
    for (;;) {
      if (this.child !== child) throw new Error('The server stopped while starting. See the Arzeno-R output for why.');
      try {
        const response = await fetch(`http://127.0.0.1:${port}/healthz`);
        if (response.ok) break;
      } catch {
        // Not listening yet.
      }
      if (Date.now() > deadline) {
        this.stop();
        throw new Error('The server did not start within 20 seconds.');
      }
      await sleep(150);
    }
    this.output.appendLine('The server is ready.');
    return { port, token, folder };
  }

  /** A line in the server log, so that the editor's side of a problem can be read next to the server's. */
  note(line: string): void {
    this.output.appendLine(line);
    this.logStream?.write(`extension: ${line}\n`);
  }

  stop(): void {
    const child = this.child;
    this.child = undefined;
    this.starting = undefined;
    if (child && child.exitCode === null) {
      if (process.platform === 'win32' && child.pid) {
        // The server's own children (a shell the agent started) go with it.
        spawn('taskkill', ['/PID', String(child.pid), '/T', '/F'], { windowsHide: true, stdio: 'ignore' });
      } else {
        child.kill('SIGTERM');
      }
    }
    this.logStream?.end();
    this.logStream = undefined;
  }

  async restart(): Promise<void> {
    this.stop();
    await sleep(300);
  }
}
