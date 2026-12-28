'use strict';
// Arzeno-R desktop: the Rust server as a child process, shown in its own window. The server listens on this machine
// only, on a free port, and signs the window in with a random token made here (nothing else gets in without a password).
const { app, BrowserWindow, dialog, ipcMain, Menu, shell } = require('electron');
const { spawn } = require('child_process');
const crypto = require('crypto');
const fs = require('fs');
const net = require('net');
const path = require('path');

const exe = process.platform === 'win32' ? '.exe' : '';
const smoke = process.env.ARZENO_SMOKE_SCREENSHOT;
let window;
let server; // { child, port, token, folder }
let log;

app.setName('Arzeno-R');
if (smoke) {
  // A smoke run must not collide with an app the user has open: its own profile, no single-instance lock.
  app.setPath('userData', path.join(app.getPath('temp'), 'arzeno-r-smoke'));
} else if (!app.requestSingleInstanceLock()) {
  app.quit();
}

const stateFile = () => path.join(app.getPath('userData'), 'desktop.json');
const readState = () => {
  try { return JSON.parse(fs.readFileSync(stateFile(), 'utf8')); } catch { return {}; }
};
const writeState = (changes) => fs.writeFileSync(stateFile(), JSON.stringify({ ...readState(), ...changes }, null, 2));
const isDirectory = (folder) => {
  try { return fs.statSync(folder).isDirectory(); } catch { return false; }
};

// Packaged: the server and the web UI ship in resources/server. From a checkout: the release build next to this folder.
function locate() {
  const packaged = path.join(process.resourcesPath, 'server');
  if (app.isPackaged) return { binary: path.join(packaged, `arzeno${exe}`), web: path.join(packaged, 'web') };
  const root = path.resolve(__dirname, '..');
  return { binary: path.join(root, 'target', 'release', `arzeno${exe}`), web: path.join(root, 'web') };
}

function freePort() {
  return new Promise((resolve, reject) => {
    const probe = net.createServer();
    probe.once('error', reject);
    probe.listen(0, '127.0.0.1', () => {
      const { port } = probe.address();
      probe.close(() => resolve(port));
    });
  });
}

async function startServer(folder) {
  const { binary, web } = locate();
  if (!fs.existsSync(binary)) throw new Error(`The server was not found: ${binary}`);
  const data = path.join(app.getPath('userData'), 'server');
  const temp = path.join(app.getPath('temp'), 'arzeno-r-agent');
  for (const dir of [data, temp, path.join(data, 'projects')]) fs.mkdirSync(dir, { recursive: true });
  const port = await freePort();
  const token = crypto.randomBytes(24).toString('hex');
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
      ARZENO_WEB_ROOT: web,
      // The agent works as the person at this computer: their own home (git, package managers), a temp of its own.
      ARZENO_AGENT_HOME: app.getPath('home'),
      ARZENO_AGENT_TEMP: temp,
      ARZENO_BROWSER_PROFILE: path.join(data, 'browser-profile'),
      ARZENO_ALLOW_INSECURE_HTTP: '1',
      ARZENO_LOCAL_TOKEN: token,
      ARZENO_LOCAL_USER: 'desktop',
      ARZENO_UPDATE_HINT: 'The Windows installer version and the Linux AppImage download a new version by themselves and install it when you close the app. Otherwise download it from the release page.'
    }
  });
  const forward = (chunk) => log.write(chunk);
  child.stdout.on('data', forward);
  child.stderr.on('data', forward);
  child.on('error', (error) => log.write(`Could not run the server: ${error.message}\n`));
  server = { child, port, token, folder };
  const deadline = Date.now() + 20000;
  for (;;) {
    if (child.exitCode !== null) throw new Error('The server stopped while starting. See the log for why.');
    try {
      if ((await fetch(`http://127.0.0.1:${port}/healthz`)).ok) return;
    } catch {
      // Not listening yet.
    }
    if (Date.now() > deadline) throw new Error('The server did not start within 20 seconds.');
    await new Promise((resolve) => setTimeout(resolve, 150));
  }
}

function stopServer() {
  const child = server?.child;
  server = undefined;
  if (!child || child.exitCode !== null) return;
  // The server's own children (a shell the agent started) go with it.
  if (process.platform === 'win32') spawn('taskkill', ['/PID', String(child.pid), '/T', '/F'], { windowsHide: true, stdio: 'ignore' });
  else child.kill('SIGTERM');
}

const loginUrl = () => `http://127.0.0.1:${server.port}/local-login?token=${server.token}&project=${encodeURIComponent(projectName(server.folder))}`;
// The server's own rule for a folder's name as a project.
const projectName = (folder) => path.basename(folder).replace(/[^A-Za-z0-9._-]/g, '-').replace(/^[._-]+/, '').slice(0, 64) || 'workspace';

async function chooseFolder() {
  const result = await dialog.showOpenDialog(window, { title: 'Choose the project folder Arzeno-R works on', properties: ['openDirectory', 'createDirectory'] });
  return result.canceled ? undefined : result.filePaths[0];
}

async function open(folder) {
  stopServer();
  try {
    await startServer(folder);
    writeState({ folder });
    window.setTitle(`${path.basename(folder)} - Arzeno-R`);
    await window.loadURL(loginUrl());
  } catch (error) {
    dialog.showErrorBox('Arzeno-R could not start', `${error.message}\n\nLog: ${log.path}`);
  }
}

function buildMenu() {
  Menu.setApplicationMenu(Menu.buildFromTemplate([
    ...(process.platform === 'darwin' ? [{ role: 'appMenu' }] : []),
    {
      label: 'File',
      submenu: [
        { label: 'Open Folder…', accelerator: 'CmdOrCtrl+O', click: async () => { const folder = await chooseFolder(); if (folder) await open(folder); } },
        { label: 'Show Log', click: () => shell.showItemInFolder(log.path) },
        { type: 'separator' },
        { role: process.platform === 'darwin' ? 'close' : 'quit' }
      ]
    },
    { role: 'editMenu' },
    { role: 'viewMenu' },
    { role: 'windowMenu' }
  ]));
}

// Only the Windows installer and the AppImage can replace themselves; the others show the release page in About.
const canUpdate = () => app.isPackaged && process.platform !== 'darwin' && !process.env.PORTABLE_EXECUTABLE_DIR && !(process.platform === 'linux' && !process.env.APPIMAGE);

function updater() {
  const { autoUpdater } = require('electron-updater');
  autoUpdater.allowPrerelease = app.getVersion().startsWith('0.');
  return autoUpdater;
}

function updateQuietly() {
  if (!canUpdate()) return;
  updater().checkForUpdatesAndNotify().catch((error) => log.write(`update check: ${error.message}\n`));
}

// The install button in About: download the newer version (or take the one already downloaded) and restart into it.
async function installUpdate() {
  try {
    const autoUpdater = updater();
    const check = await autoUpdater.checkForUpdates();
    if (!check?.isUpdateAvailable) return `You have the latest version (${app.getVersion()}).`;
    await autoUpdater.downloadUpdate();
    // After the reply has reached the page: the install closes the app.
    setTimeout(() => autoUpdater.quitAndInstall(false, true), 500);
    return `Arzeno-R ${check.updateInfo.version} is downloaded. Restarting to install it.`;
  } catch (error) {
    log.write(`update install: ${error.message}\n`);
    return `The update could not be installed: ${error.message}`;
  }
}

app.whenReady().then(async () => {
  const logPath = path.join(app.getPath('userData'), 'arzeno-r.log');
  log = fs.createWriteStream(logPath, { flags: 'a' });
  const bounds = readState().bounds || { width: 1280, height: 860 };
  window = new BrowserWindow({ ...bounds, minWidth: 640, minHeight: 480, title: 'Arzeno-R', backgroundColor: '#17171a', icon: path.join(__dirname, 'build', 'icon.png'), webPreferences: { contextIsolation: true, nodeIntegration: false, sandbox: true, preload: path.join(__dirname, 'preload.js'), additionalArguments: canUpdate() ? ['--arzeno-can-update'] : [] } });
  window.on('close', () => writeState({ bounds: window.getBounds() }));
  window.on('page-title-updated', (event) => event.preventDefault());
  const own = (url) => !!server && url.startsWith(`http://127.0.0.1:${server.port}/`);
  // Only the server's own page may start an install.
  ipcMain.handle('arzeno:install-update', (event) => {
    if (!canUpdate() || !own(event.senderFrame.url)) throw new Error('Not allowed.');
    return installUpdate();
  });
  window.webContents.setWindowOpenHandler(({ url }) => {
    if (/^https?:/.test(url) && !own(url)) void shell.openExternal(url);
    return { action: 'deny' };
  });
  window.webContents.on('will-navigate', (event, url) => {
    if (own(url)) return;
    event.preventDefault();
    if (/^https?:/.test(url)) void shell.openExternal(url);
  });
  buildMenu();
  const last = process.env.ARZENO_SMOKE_FOLDER || readState().folder;
  const folder = last && isDirectory(last) ? last : await chooseFolder();
  if (!folder) return app.quit();
  await open(folder);
  if (smoke) {
    await new Promise((resolve) => setTimeout(resolve, 4000));
    fs.writeFileSync(smoke, (await window.webContents.capturePage()).toPNG());
    app.quit();
  } else {
    updateQuietly();
  }
});

app.on('second-instance', () => {
  if (window?.isMinimized()) window.restore();
  window?.focus();
});
app.on('window-all-closed', () => app.quit());
app.on('quit', stopServer);
