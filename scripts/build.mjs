#!/usr/bin/env node
/**
 * Cross-platform builder & unit-test runner for AETHER-V10 native binaries (macOS / Linux / WSL).
 * Auto-discovers `cargo` and `go` across user PATH and standard installation directories.
 */
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

export function buildPortableEnv(extraEnv = {}) {
  const home = os.homedir();
  const extraDirs = [
    path.join(home, '.cargo', 'bin'),
    path.join(home, 'go', 'bin'),
    '/usr/local/go/bin',
    '/opt/homebrew/bin',
    '/usr/local/bin',
  ].filter((d) => fs.existsSync(d));
  const sep = process.platform === 'win32' ? ';' : ':';
  const curPath = process.env.PATH || '';
  const merged = [...new Set([...curPath.split(sep).filter(Boolean), ...extraDirs])].join(sep);
  return { ...process.env, PATH: merged, ...extraEnv };
}

function runChecked(cmd, args, cwd, env, installHint) {
  const probe = spawnSync(cmd, ['--version'], { cwd, env, encoding: 'utf8' });
  if (probe.error && probe.error.code === 'ENOENT') {
    const altProbe = spawnSync(cmd, ['version'], { cwd, env, encoding: 'utf8' });
    if (altProbe.error && altProbe.error.code === 'ENOENT') {
      throw new Error(`Missing tool '${cmd}'. ${installHint}`);
    }
  }
  const res = spawnSync(cmd, args, { cwd, env, stdio: 'inherit' });
  if (res.error) throw res.error;
  if (res.status !== 0) {
    throw new Error(`Command failed (exit ${res.status}): ${cmd} ${args.join(' ')}`);
  }
}

export function buildAll({ runTests = false } = {}) {
  const env = buildPortableEnv();
  const binDir = path.join(rootDir, 'bin');
  const rustDir = path.join(rootDir, 'rust-core');
  const goDir = path.join(rootDir, 'go-gateway');
  const exeSuffix = process.platform === 'win32' ? '.exe' : '';

  fs.mkdirSync(binDir, { recursive: true });

  if (runTests) {
    console.log('==> [1/2] Running Rust kernel unit tests (cargo test)...');
    runChecked('cargo', ['test'], rustDir, env, 'Install Rust via https://rustup.rs');
    console.log('==> [2/2] Running Go gateway unit tests (go test ./...)...');
    runChecked('go', ['test', './...'], goDir, env, 'Install Go 1.24+ via https://go.dev/dl/');
    return;
  }

  console.log('==> [1/3] Compiling Rust kernel (v9-kernel)...');
  runChecked('cargo', ['build', '--release'], rustDir, env, 'Install Rust via https://rustup.rs');
  const builtKernel = path.join(rustDir, 'target', 'release', `v9-kernel${exeSuffix}`);
  const dstKernel = path.join(binDir, `v9-kernel${exeSuffix}`);
  fs.copyFileSync(builtKernel, `${dstKernel}.tmp`);
  fs.chmodSync(`${dstKernel}.tmp`, 0o755);
  fs.renameSync(`${dstKernel}.tmp`, dstKernel);

  console.log('==> [2/3] Compiling Go autonomous daemon (v9-daemon)...');
  const dstDaemon = path.join(binDir, `v9-daemon${exeSuffix}`);
  runChecked(
    'go',
    ['build', '-ldflags=-s -w', '-o', `${dstDaemon}.tmp`, './cmd/v9-daemon'],
    goDir,
    env,
    'Install Go 1.24+ via https://go.dev/dl/',
  );
  fs.chmodSync(`${dstDaemon}.tmp`, 0o755);
  fs.renameSync(`${dstDaemon}.tmp`, dstDaemon);

  console.log('==> [3/3] Compiling Go operator CLI (v9)...');
  const dstCli = path.join(binDir, `v9${exeSuffix}`);
  runChecked(
    'go',
    ['build', '-ldflags=-s -w', '-o', `${dstCli}.tmp`, './cmd/v9'],
    goDir,
    env,
    'Install Go 1.24+ via https://go.dev/dl/',
  );
  fs.chmodSync(`${dstCli}.tmp`, 0o755);
  fs.renameSync(`${dstCli}.tmp`, dstCli);

  console.log(`==> Build complete: ${dstKernel}, ${dstDaemon}, ${dstCli}`);
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  const runTests = process.argv.includes('--test');
  try {
    buildAll({ runTests });
  } catch (err) {
    console.error(`[build error] ${err.message}`);
    process.exitCode = 1;
  }
}
