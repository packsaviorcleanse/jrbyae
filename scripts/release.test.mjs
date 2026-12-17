import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { loadHistoricalDataset, resolveHistory } from '../backtest/v10_acceptance_backtest.mjs';
import { runV10AcceptanceVerify, writeV9BarsBin } from './v10_acceptance_verify.mjs';

const repo = fileURLToPath(new URL('../', import.meta.url));
function tempRepo(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'aether-check-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  for (const dir of ['state/v9', 'scripts', 'config', 'node_modules/.bin', 'data/v9/bars']) {
    fs.mkdirSync(path.join(root, dir), { recursive: true });
  }
  return root;
}

function mcpFixture(t) {
  const root = tempRepo(t);
  for (const f of ['scripts/immutable_floors.mjs', 'scripts/okx_readonly.mjs', 'state/governance.json', 'config/v9.json']) {
    fs.copyFileSync(path.join(repo, f), path.join(root, f));
  }
  const pluginPath = '.agents/plugins/okx-trade-kit';
  const config = JSON.parse(fs.readFileSync(path.join(repo, pluginPath, 'mcp_config.json')));
  const { command, args } = config.mcpServers['okx-trade'];
  assert.equal(command, 'node');
  const entry = path.resolve(root, args[0].replace('${PLUGIN_ROOT}', pluginPath));
  assert.equal(entry, path.join(root, 'scripts/okx_readonly.mjs'));
  return { root, entry, args: args.slice(1), bin: path.join(root, 'node_modules/.bin/okx-trade-mcp') };
}

test('plugin starts the guarded MCP with the local profile and read-only tools', t => {
  const { root, entry, args, bin } = mcpFixture(t);
  fs.writeFileSync(path.join(root, 'config/v9.local.json'), JSON.stringify({ account: { profile: 'test-only' } }));
  fs.writeFileSync(bin,
    '#!/bin/sh\n[ -z "$OKX_DEMO" ] || exit 9\nprintf "%s\\n" "$@"\n', { mode: 0o700 });
  const run = (...extra) => spawnSync(process.execPath, [entry, ...args, ...extra], {
    cwd: root, env: { PATH: process.env.PATH, HOME: root, OKX_DEMO: 'true' }, encoding: 'utf8',
  });
  const result = run();
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(result.stdout.trim().split('\n').slice(0, 3), ['--profile', 'test-only', '--read-only']);
  for (const flag of ['--profile=another', '--live', '--demo', '--read-only=false']) {
    assert.notEqual(run(flag).status, 0);
  }
  assert.notEqual(run('--modules', '--profile=another').status, 0);
  assert.notEqual(run('--log-level', '--live').status, 0);
  fs.writeFileSync(path.join(root, 'state/KILL_SWITCH'), '');
  assert.match(run().stderr, /KILL_SWITCH_ACTIVE/);
});

test('installed MCP advertises only read-only tools without an account', t => {
  const { root, entry, args, bin } = mcpFixture(t);
  fs.symlinkSync(fs.realpathSync(path.join(repo, 'node_modules/.bin/okx-trade-mcp')), bin);
  const messages = [
    { id: 1, method: 'initialize', params: {
      protocolVersion: '2025-03-26', capabilities: {}, clientInfo: { name: 'offline-check', version: '1' },
    } },
    { method: 'notifications/initialized' },
    { id: 2, method: 'tools/list', params: {} },
  ];
  const input = messages.map(msg => JSON.stringify({ jsonrpc: '2.0', ...msg })).join('\n') + '\n';
  const result = spawnSync(process.execPath, [entry, ...args], {
    cwd: root, env: { PATH: process.env.PATH, HOME: root }, input, encoding: 'utf8', timeout: 15_000,
  });
  assert.equal(result.status, 0, result.stderr);
  const replies = result.stdout.trim().split('\n').map(line => JSON.parse(line));
  const tools = replies.find(r => r.id === 2)?.result?.tools;
  assert.ok(tools?.some(tool => tool.name === 'market_get_ticker'));
  assert.deepEqual(tools.filter(tool => tool.annotations?.readOnlyHint !== true).map(tool => tool.name), []);
});

test('short, gapped, or incomplete history fails with actionable diagnostics', t => {
  const root = tempRepo(t);
  const { barsDir, candlesDir } = resolveHistory(root);
  const make = (bar, hours, n) => {
    const period = hours * 3600000;
    const rows = Array.from({ length: n }, (_, i) => ({
      tsMs: Date.UTC(2024, 0, 1) + i * period, open: 1, high: 1, low: 1, close: 1,
    }));
    if (bar === '1H' && n > 4320) rows.splice(2, 1);
    writeV9BarsBin(path.join(barsDir, 'BTC-USDT-SWAP_' + bar + '.bin'), period, rows);
  };
  const load = () => loadHistoricalDataset(barsDir, candlesDir);
  assert.throws(load, /npm run history/);
  make('1H', 1, 4320);
  make('4H', 4, 100);
  assert.throws(load, /4H needs at least 1104/);
  make('1H', 1, 4321);
  assert.throws(load, /gap or misaligned/);
  fs.mkdirSync(path.join(root, 'data/history/v10'), { recursive: true });
  assert.throws(() => resolveHistory(root), /History verification failed/);
});

test('verification never accepts or overwrites a previous report when the fresh run fails', async t => {
  const rootDir = tempRepo(t);
  const report = path.join(rootDir, 'state/v9/backtest_v10_report.json');
  fs.writeFileSync(report, 'old report must not be read');
  fs.mkdirSync(path.join(rootDir, 'backtest'));
  fs.writeFileSync(path.join(rootDir, 'backtest/v10_acceptance_backtest.mjs'), 'process.exitCode = 1;');
  const result = await runV10AcceptanceVerify({ rootDir, items: [1, 3] });
  assert.equal(result.ok, false);
  assert(result.checks.some(c => c.id === 'BT_FRESH_REPLAY' && c.status === 'FAIL'));
  assert.equal(fs.readFileSync(report, 'utf8'), 'old report must not be read');
});
