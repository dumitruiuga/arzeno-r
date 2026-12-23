// Builds the Arzeno-R extension for this machine: the Rust server (release), the web UI next to it, the extension's own
// code, and one .vsix made for this system (a server executable is specific to an operating system and a processor).
//   npm run package            builds everything
//   npm run package:fast       skips cargo (uses the release build that is already there)
//   npm run build:server       only builds the server and copies it and the UI into the extension folder
const { execFileSync, spawnSync } = require('child_process');
const fs = require('fs');
const path = require('path');

const extension = path.resolve(__dirname, '..');
const root = path.resolve(extension, '..');
const args = process.argv.slice(2);
const exe = process.platform === 'win32' ? '.exe' : '';

function run(command, commandArgs, options = {}) {
  console.log(`> ${command} ${commandArgs.join(' ')}`);
  const result = spawnSync(command, commandArgs, { stdio: 'inherit', shell: process.platform === 'win32', ...options });
  if (result.status !== 0) throw new Error(`${command} failed (${result.status})`);
}

if (!args.includes('--no-cargo')) run('cargo', ['build', '--release'], { cwd: root });
// The release build passes the server it compiled (and for which system), which may be a cross-compiled one.
const binary = process.env.ARZENO_BINARY ? path.resolve(root, process.env.ARZENO_BINARY) : path.join(root, 'target', 'release', `arzeno${exe}`);
if (!fs.existsSync(binary)) throw new Error(`${binary} not found. Build the server first (cargo build --release).`);
if (!fs.existsSync(path.join(root, 'web', 'index.html'))) throw new Error('The web UI is missing: run "npm run build" in the frontend folder.');

fs.rmSync(path.join(extension, 'bin'), { recursive: true, force: true });
fs.rmSync(path.join(extension, 'web'), { recursive: true, force: true });
fs.mkdirSync(path.join(extension, 'bin'), { recursive: true });
fs.copyFileSync(binary, path.join(extension, 'bin', `arzeno${exe}`));
fs.chmodSync(path.join(extension, 'bin', `arzeno${exe}`), 0o755);
fs.cpSync(path.join(root, 'web'), path.join(extension, 'web'), { recursive: true });
fs.copyFileSync(path.join(root, 'THIRD_PARTY_NOTICES.md'), path.join(extension, 'THIRD_PARTY_NOTICES.md'));
console.log('Copied the server and the web UI into the extension folder.');
if (args.includes('--server-only')) process.exit(0);

run('npx', ['tsc', '-p', '.'], { cwd: extension });
const version = require(path.join(extension, 'package.json')).version;
const targets = { 'win32-x64': 'win32-x64', 'win32-arm64': 'win32-arm64', 'linux-x64': 'linux-x64', 'linux-arm64': 'linux-arm64', 'darwin-x64': 'darwin-x64', 'darwin-arm64': 'darwin-arm64' };
const target = process.env.ARZENO_VSCE_TARGET || targets[`${process.platform}-${process.arch}`];
const out = path.join(extension, `arzeno-r-${version}${target ? `-${target}` : ''}.vsix`);
run('npx', ['vsce', 'package', ...(target ? ['--target', target] : []), '--allow-missing-repository', '--skip-license', '-o', out], { cwd: extension });
console.log(`\nBuilt ${out}\nInstall it with:  code --install-extension "${out}"`);
