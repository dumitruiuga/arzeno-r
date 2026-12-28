'use strict';
// What the page may ask of the desktop app. The server cannot replace the installed app, so the About section's
// install button comes here. Only offered where this copy can replace itself (main.js says so with the argument).
const { contextBridge, ipcRenderer } = require('electron');

if (process.argv.includes('--arzeno-can-update')) {
  contextBridge.exposeInMainWorld('arzenoDesktop', {
    installUpdate: () => ipcRenderer.invoke('arzeno:install-update')
  });
}
