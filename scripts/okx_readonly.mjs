#!/usr/bin/env node
/**
 * Guarded project-local read-only OKX CLI & MCP wrapper.
 * Reads target OKX profile from config/v9.local.json (if present) or config/v9.json,
 * verifies immutable_floors.mjs SHA-256 integrity, enforces audit logging (blocks --no-log),
 * strips raw credential env overrides, and allows read-only queries exclusively.
 */
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { verifyImmutableFloorsIntegrity } from './immutable_floors.mjs';

const rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

const READ_COMMANDS = new Set([
  'account balance', 'account balance-all', 'account asset-balance', 'account config',
  'account bills', 'account fees', 'account positions', 'account positions-history', 'account audit',
  'market ticker', 'market tickers', 'market orderbook', 'market candles', 'market funding-rate',
  'market open-interest', 'market index-ticker', 'market instruments', 'market mark-price',
  'swap positions', 'swap get', 'swap get-leverage', 'swap orders', 'swap fills', 'swap algo orders',
  'option instruments', 'option greeks', 'option positions', 'option get', 'option orders',
  'option fills', 'option algo orders', 'spot get', 'spot orders', 'spot fills', 'spot algo orders',
  'news economic-calendar',
]);

function block(code, msg) {
  throw Object.assign(new Error(`BLOCKED [${code}]: ${msg}`), { code });
}

export function loadActiveConfig(customRoot = rootDir) {
  const localCfg = path.join(customRoot, 'config', 'v9.local.json');
  const baseCfg = path.join(customRoot, 'config', 'v9.json');
  const target = fs.existsSync(localCfg) ? localCfg : baseCfg;
  return JSON.parse(fs.readFileSync(target, 'utf8'));
}

function buildSanitizedEnv() {
  const env = { ...process.env, NODE_USE_ENV_PROXY: '1', OKX_UPDATE_CHECK: 'false' };
  for (const k of ['OKX_API_KEY', 'OKX_SECRET_KEY', 'OKX_PASSPHRASE', 'OKX_API_BASE_URL', 'OKX_DEMO', 'OKX_SITE', 'OKX_PROFILE', 'OKX_ENV']) {
    delete env[k];
  }
  return env;
}

export function runReadOnlyOkx(rawArgs, { mcpMode = false } = {}) {
  const stateRoot = path.join(rootDir, 'state');
  verifyImmutableFloorsIntegrity(undefined, { stateRoot, throwOnFail: true });
  if (fs.existsSync(path.join(stateRoot, 'KILL_SWITCH'))) {
    block('KILL_SWITCH_ACTIVE', 'state/KILL_SWITCH blocks exchange dispatch.');
  }
  const cfg = loadActiveConfig(rootDir);
  const allowedProfile = String(cfg?.account?.profile || 'sandbox').trim() || 'sandbox';
  const env = buildSanitizedEnv();

  if (mcpMode) {
    const passthrough = [];
    let hasModules = false;
    for (let i = 0; i < rawArgs.length; i++) {
      const a = String(rawArgs[i]);
      if (a === 'setup' || !a.startsWith('-')) block('WRITE_POLICY_BLOCKED', `Unsupported MCP argument: ${a}`);
      if (/^--no-log(?:=|$)/.test(a)) block('AUDIT_REQUIRED', '--no-log is prohibited.');
      if (/^--(?:live|demo|site|env)(?:=|$)/.test(a)) block('ACCOUNT_IDENTITY_MISMATCH', 'Environment overrides are prohibited.');
      if (a === '--profile' || a.startsWith('--profile=')) {
        const v = a === '--profile' ? rawArgs[++i] : a.slice(10);
        if (v !== allowedProfile) block('ACCOUNT_IDENTITY_MISMATCH', `Only --profile ${allowedProfile} is permitted.`);
        continue;
      }
      if (a === '--read-only') continue;
      if (a === '--help' || a === '--version') { passthrough.push(a); continue; }
      if (/^--(?:modules|log-level)(?:=|$)/.test(a)) {
        const [flag] = a.split('=', 1);
        const value = a === flag ? rawArgs[++i] : a.slice(flag.length + 1);
        if (!value || !value.trim() || value.trimStart().startsWith('-')) {
          block('INVALID_CLI_ARGUMENTS', `Missing value for ${flag}.`);
        }
        if (flag === '--modules') hasModules = true;
        passthrough.push(flag, value);
        continue;
      }
      block('INVALID_CLI_ARGUMENTS', `Unsupported flag: ${a}`);
    }
    const bin = path.join(rootDir, 'node_modules', '.bin', 'okx-trade-mcp');
    const mcpArgs = [
      '--profile', allowedProfile, '--read-only',
      ...(hasModules ? [] : ['--modules', 'market,account,swap,option,smartmoney,news']),
      ...passthrough,
    ];
    const res = spawnSync(bin, mcpArgs, { cwd: rootDir, stdio: 'inherit', env });
    if (res.error) throw res.error;
    process.exitCode = res.status ?? 0;
    return;
  }

  if (rawArgs.length === 0) {
    block('INVALID_INTENT', 'Provide a read-only OKX query (e.g. account balance, swap positions, market ticker BTC-USDT-SWAP).');
  }
  const clean = [];
  for (let i = 0; i < rawArgs.length; i++) {
    const a = String(rawArgs[i]);
    if (a === '--') block('INVALID_CLI_ARGUMENTS', 'Unexpected CLI option terminator.');
    if (/^--no-log(?:=|$)/.test(a)) block('AUDIT_REQUIRED', '--no-log is prohibited.');
    if (/^--(?:live|demo|site|env)(?:=|$)/.test(a)) block('ACCOUNT_IDENTITY_MISMATCH', 'Environment overrides are prohibited.');
    if (a === '--profile' || a.startsWith('--profile=')) {
      const v = a === '--profile' ? rawArgs[++i] : a.slice(10);
      if (v !== allowedProfile) block('ACCOUNT_IDENTITY_MISMATCH', `Only --profile ${allowedProfile} is permitted.`);
      continue;
    }
    if (a !== '--json') clean.push(a);
  }
  const key = clean[1] === 'algo' ? clean.slice(0, 3).join(' ') : clean.slice(0, 2).join(' ');
  if (!READ_COMMANDS.has(key)) {
    block('WRITE_POLICY_BLOCKED', `Direct write or unapproved OKX CLI command (${key}) is prohibited; route writes through ./bin/v9 or ./bin/v9-daemon.`);
  }
  const okxBin = path.join(rootDir, cfg?.paths?.okxCliBin || 'node_modules/.bin/okx');
  const res = spawnSync(okxBin, ['--profile', allowedProfile, ...clean, '--json'], {
    cwd: rootDir,
    encoding: 'utf8',
    timeout: 20_000,
    env,
  });
  if (res.error) throw res.error;
  if (res.status !== 0) {
    throw new Error((res.stderr || res.stdout || `okx exited with ${res.status}`).trim());
  }
  process.stdout.write(res.stdout);
}

if (process.argv[1] && fs.existsSync(process.argv[1]) &&
    import.meta.url === pathToFileURL(fs.realpathSync(process.argv[1])).href) {
  const argv = process.argv.slice(2);
  const mcpMode = argv[0] === '--mcp';
  const rest = mcpMode ? argv.slice(1) : argv;
  try {
    runReadOnlyOkx(rest, { mcpMode });
  } catch (err) {
    console.error(err.message);
    process.exitCode = 1;
  }
}
