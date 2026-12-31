#!/usr/bin/env node
// Publishes a new version of this repository, start to finish: checks, commit, version bump, push of main, the CI on
// GitHub, then the tag v<version>, which starts the Release workflow (installers, extension, server image).
// The same file is used in arzeno (package.json) and arzeno-r (Cargo.toml).
//
//   release                      the next patch version (0.17.15 -> 0.17.16); asks before it changes anything
//   release minor | major        the next minor or major version
//   release 0.18.0               exactly this version
//
//   --message "text"             commit message for changes that are not committed yet (asked for otherwise)
//   --dry-run                    checks and plan only: changes nothing, sends nothing
//   --skip-tests                 without the local tests (the ones on GitHub still have to pass)
//   --no-wait                    tags without waiting for the CI, and does not follow the release
//   --yes                        no questions
//
// Stopped halfway (the CI failed, no network)? Fix it and run it again: a version whose tag is not on GitHub yet is
// taken up again instead of being skipped. With GH_TOKEN set, GitHub is
// asked with your account, which allows more questions an hour.
'use strict';

const fs = require('fs');
const path = require('path');
const readline = require('readline');
const { spawnSync } = require('child_process');

const root = path.resolve(__dirname, '..');
const rust = fs.existsSync(path.join(root, 'Cargo.toml'));
/** Never committed by this script, whatever .gitignore says. */
const SECRET = /(^|\/)(\.env(\.(?!example|sample)[^/]*)?|id_(rsa|ed25519)|credentials\.json|[^/]*\.(pem|key|pfx|p12))$/i;
const POLL_MS = 120_000;

function parseArgs(list) {
  const options = { bump: 'patch', dryRun: false, skipTests: false, wait: true, yes: false };
  for (let index = 0; index < list.length; index++) {
    const item = list[index];
    if (item === '--dry-run') options.dryRun = true;
    else if (item === '--skip-tests') options.skipTests = true;
    else if (item === '--no-wait') options.wait = false;
    else if (item === '--yes' || item === '-y') options.yes = true;
    else if (item === '--version') options.bump = list[++index];
    else if (item === '--message' || item === '-m') options.message = list[++index];
    else if (/^(patch|minor|major|\d+\.\d+\.\d+)$/.test(item)) options.bump = item;
    else throw new Error(`Unknown option: ${item}`);
  }
  if (!/^(patch|minor|major|\d+\.\d+\.\d+)$/.test(options.bump || '')) throw new Error('Give patch, minor, major or a version like 0.18.0.');
  return options;
}

function nextVersion(current, bump) {
  const [major, minor, patch] = current.split('.').map(Number);
  if (bump === 'major') return `${major + 1}.0.0`;
  if (bump === 'minor') return `${major}.${minor + 1}.0`;
  if (bump === 'patch') return `${major}.${minor}.${patch + 1}`;
  const wanted = bump.split('.').map(Number);
  const order = wanted[0] - major || wanted[1] - minor || wanted[2] - patch;
  if (order <= 0) throw new Error(`${bump} is not newer than ${current}.`);
  return bump;
}

function git(...args) {
  const result = spawnSync('git', args, { cwd: root, encoding: 'utf8' });
  if (result.status !== 0) throw new Error(`git ${args.join(' ')}: ${(result.stderr || '').trim() || `exit ${result.status}`}`);
  return result.stdout.trimEnd();
}

function run(command, args, folder = '.') {
  console.log(`\n> ${folder === '.' ? '' : `(${folder}) `}${command} ${args.join(' ')}`);
  // npm and npx are .cmd files on Windows, so they need a shell there; their arguments here are fixed words.
  const shell = process.platform === 'win32' && /^np[mx]$/.test(command);
  const result = shell
    ? spawnSync([command, ...args].join(' '), { cwd: path.join(root, folder), stdio: 'inherit', shell: true })
    : spawnSync(command, args, { cwd: path.join(root, folder), stdio: 'inherit' });
  if (result.error) throw new Error(`${command}: ${result.error.message}`);
  if (result.status !== 0) throw new Error(`${command} ${args.join(' ')} failed (exit ${result.status}).`);
}

function ask(question) {
  const lines = readline.createInterface({ input: process.stdin, output: process.stdout });
  return new Promise((resolve) => {
    let answered = false;
    lines.on('close', () => { if (!answered) resolve(''); });
    lines.question(question, (answer) => { answered = true; lines.close(); resolve(answer.trim()); });
  });
}

// ===== The version =====

const versionFile = path.join(root, rust ? 'Cargo.toml' : 'package.json');
const VERSION_LINE = rust ? /^(version\s*=\s*")(\d+\.\d+\.\d+)(")/m : /("version"\s*:\s*")(\d+\.\d+\.\d+)(")/;

function readVersion() {
  const match = VERSION_LINE.exec(fs.readFileSync(versionFile, 'utf8'));
  if (!match) throw new Error(`No plain version in ${path.basename(versionFile)}.`);
  return match[2];
}

/** Writes the version in the manifest and its lock file, leaving the rest of both as it is. */
function writeVersion(version) {
  const replace = (file, pattern) => {
    const before = fs.readFileSync(file, 'utf8');
    const after = before.replace(pattern, `$1${version}$3`);
    if (after === before) throw new Error(`Could not set the version in ${path.basename(file)}.`);
    fs.writeFileSync(file, after, 'utf8');
  };
  replace(versionFile, VERSION_LINE);
  if (rust) {
    replace(path.join(root, 'Cargo.lock'), /(\[\[package\]\]\r?\nname = "arzeno"\r?\nversion = ")([^"]+)(")/);
    return ['Cargo.toml', 'Cargo.lock'];
  }
  const lock = path.join(root, 'package-lock.json');
  replace(lock, /("version"\s*:\s*")([^"]+)(")/);
  replace(lock, /("packages"\s*:\s*\{\s*""\s*:\s*\{[^{}]*?"version"\s*:\s*")([^"]+)(")/);
  return ['package.json', 'package-lock.json'];
}

// ===== Checks =====

function check(options) {
  if (rust) {
    if (!fs.existsSync(path.join(root, 'frontend', 'node_modules'))) run('npm', ['ci'], 'frontend');
    run('npm', ['run', 'type-check'], 'frontend');
    // web/ is what the server ships: built from the sources that are being released.
    if (!options.dryRun) run('npm', ['run', 'build'], 'frontend');
    if (!options.skipTests) run('cargo', ['test', '--locked']);
    return;
  }
  run('npx', ['tsc', '--noEmit']);
  run('npx', ['tsc', '--noEmit', '-p', 'tsconfig.webview.json']);
  if (!options.skipTests) run('npx', ['vitest', 'run', '--testTimeout=60000']);
}

// ===== GitHub =====

function repository() {
  const match = /github\.com[:/]([^/]+)\/(.+?)(?:\.git)?$/.exec(git('remote', 'get-url', 'origin'));
  return match ? `${match[1]}/${match[2]}` : undefined;
}

async function workflowRun(repo, sha, name) {
  const token = process.env.GH_TOKEN || process.env.GITHUB_TOKEN;
  const response = await fetch(`https://api.github.com/repos/${repo}/actions/runs?head_sha=${sha}&per_page=20`, {
    headers: { Accept: 'application/vnd.github+json', 'User-Agent': 'release-script', ...(token ? { Authorization: `Bearer ${token}` } : {}) }
  });
  if (response.status === 403 || response.status === 429) {
    // 60 questions an hour without a token: the answer says when the next hour starts.
    const reset = Number(response.headers.get('x-ratelimit-reset')) * 1000;
    const pause = Math.min(Math.max(reset - Date.now(), 60_000), 3_600_000) + 5_000;
    console.log(`  GitHub wants a pause (too many questions this hour; GH_TOKEN avoids it). Going on at ${new Date(Date.now() + pause).toLocaleTimeString()}.`);
    await new Promise((resolve) => setTimeout(resolve, pause));
    return undefined;
  }
  if (!response.ok) throw new Error(`GitHub answered ${response.status}.`);
  return ((await response.json()).workflow_runs || []).find((item) => item.name === name);
}

/** Waits for a workflow of this commit to end; true when it passed. */
async function follow(repo, sha, name, poll = POLL_MS) {
  console.log(`\nWaiting for "${name}" on GitHub: https://github.com/${repo}/actions`);
  let shown = '';
  let failures = 0;
  for (let round = 0; round < 80; round++) {
    let found;
    try {
      found = await workflowRun(repo, sha, name);
      failures = 0;
    } catch (error) {
      // A dropped connection is tried again; a refusal is not.
      if (/^GitHub/.test(error.message) || ++failures > 5) throw error;
    }
    const state = found ? found.conclusion || found.status : 'not started yet';
    if (state !== shown) console.log(`  ${new Date().toLocaleTimeString()}  ${state}`);
    shown = state;
    if (found?.status === 'completed') {
      if (found.conclusion !== 'success') console.log(`  ${found.html_url}`);
      return found.conclusion === 'success';
    }
    await new Promise((resolve) => setTimeout(resolve, poll));
  }
  throw new Error(`"${name}" did not finish in two hours.`);
}

// ===== The release =====

async function main() {
  const options = parseArgs(process.argv.slice(2));
  const confirm = async (question) => options.yes || /^(y|yes|d|da)$/i.test(await ask(`${question} [y/N] `));
  const repo = repository();

  git('fetch', '--quiet', 'origin');
  const branch = git('rev-parse', '--abbrev-ref', 'HEAD');
  if (branch !== 'main') throw new Error(`You are on "${branch}". Bring it into main first:\n  git switch main\n  git merge ${branch}`);
  if (Number(git('rev-list', '--count', 'HEAD..origin/main')) > 0) throw new Error('GitHub has commits that are not here. Run: git pull --rebase');

  const current = readVersion();
  const onOrigin = (version) => Boolean(git('ls-remote', '--tags', 'origin', `refs/tags/v${version}`));
  // Bumped by an earlier run that did not get to the tag: that version is the one to release.
  const resumed = !onOrigin(current) && (options.bump === 'patch' || options.bump === current);
  const version = resumed ? current : nextVersion(current, options.bump);
  const tag = `v${version}`;
  if (!resumed && onOrigin(version)) throw new Error(`The tag ${tag} is already on GitHub.`);

  const pending = () => git('-c', 'core.quotepath=off', 'status', '--porcelain', '--untracked-files=all').split('\n').filter(Boolean);
  const changes = pending();
  const unpushed = git('log', '--oneline', 'origin/main..HEAD').split('\n').filter(Boolean);
  console.log(`\n${repo || root}: ${resumed ? `${version} (its tag is not on GitHub yet)` : `${current} -> ${version}`}`);
  if (unpushed.length) console.log(`\nCommits to push:\n  ${unpushed.join('\n  ')}`);
  if (changes.length) console.log(`\nNot committed yet, will be included:\n  ${changes.join('\n  ')}`);
  if (!changes.length && !unpushed.length && !resumed) console.log('\nNote: nothing has changed since what is already on GitHub.');

  const refuseSecrets = (list) => {
    const secret = list.map((line) => line.slice(3).replace(/^.* -> /, '').replace(/^"|"$/g, '')).filter((file) => SECRET.test(file));
    if (secret.length) throw new Error(`These look like secrets and must not be published: ${secret.join(', ')}. Add them to .gitignore or move them away.`);
  };
  refuseSecrets(changes);

  if (options.dryRun) {
    check(options);
    console.log(`\nDry run: the checks passed and nothing was changed. A real run would push main, ${options.wait ? 'wait for the CI, ' : ''}and push the tag ${tag}, which publishes the release.`);
    return;
  }

  let message = options.message;
  if (changes.length && !message) message = options.yes ? '' : await ask('\nCommit message for these changes: ');
  if (changes.length && !message) throw new Error('Changes that are not committed need a message (--message "text").');
  if (!await confirm(`\nPublish ${version}? Everything above becomes public on GitHub.`)) throw new Error('Cancelled. Nothing was changed.');

  check(options);
  const after = pending();
  if (after.length) {
    refuseSecrets(after);
    git('add', '--all');
    git('commit', '--quiet', '-m', message || 'Rebuild the web interface');
  }
  if (!resumed) {
    git('add', ...writeVersion(version));
    git('commit', '--quiet', '-m', `Bump version to ${version}`);
  }
  run('git', ['push', 'origin', 'main']);

  const sha = git('rev-parse', 'HEAD');
  if (options.wait && repo && !await follow(repo, sha, 'CI')) throw new Error(`The CI failed, so ${tag} was not tagged and nothing was published. Fix it and run this again: it goes on with ${version}.`);

  if (!git('tag', '--list', tag)) git('tag', tag, sha);
  else if (git('rev-parse', `${tag}^{commit}`) !== sha) throw new Error(`The tag ${tag} exists here on another commit. Remove it with: git tag -d ${tag}`);
  run('git', ['push', 'origin', `refs/tags/${tag}`]);
  console.log(`\nThe tag ${tag} is on GitHub: the release has started.`);

  if (options.wait && repo) {
    if (!await follow(repo, sha, 'Release')) throw new Error('The Release workflow failed. The release stays a draft; "Re-run failed jobs" on its page tries again.');
    console.log(`\nPublished: https://github.com/${repo}/releases/tag/${tag}`);
  }
}

if (require.main === module) {
  main().catch((error) => {
    console.error(`\nStopped: ${error.message}`);
    process.exitCode = 1;
  });
}

module.exports = { follow, nextVersion, parseArgs, SECRET };
