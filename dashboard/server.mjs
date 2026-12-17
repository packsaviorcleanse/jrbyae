#!/usr/bin/env node
/**
 * Standalone read-only dashboard server for AETHER-V10 (fallback viewer when v9-daemon is stopped).
 * Note: When `./bin/v9-daemon` is running, it already serves `http://127.0.0.1:3888/` natively in Go.
 * Zero external dependencies, zero hardcoded account UIDs.
 */
import fs from 'node:fs';
import { readFile } from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const dashboardDir = path.dirname(fileURLToPath(import.meta.url));
const projectDir = path.resolve(dashboardDir, '..');

function number(v) {
  if ((typeof v !== 'number' && typeof v !== 'string') || String(v).trim() === '') return null;
  const n = Number(v);
  return Number.isFinite(n) ? n : null;
}

function asList(v) {
  return Array.isArray(v) ? v : [];
}

async function readJsonOpt(filePath) {
  try {
    return JSON.parse(await readFile(filePath, 'utf8'));
  } catch {
    return null;
  }
}

async function readJsonlOpt(filePath) {
  try {
    const raw = await readFile(filePath, 'utf8');
    return raw.split('\n').filter((l) => l.trim()).map((l) => JSON.parse(l));
  } catch {
    return [];
  }
}

function loadRuntimeConfig(rootDir) {
  const localPath = path.join(rootDir, 'config', 'v9.local.json');
  const basePath = path.join(rootDir, 'config', 'v9.json');
  const p = fs.existsSync(localPath) ? localPath : basePath;
  try {
    return JSON.parse(fs.readFileSync(p, 'utf8'));
  } catch {
    return {};
  }
}

export async function fetchDashboardData(options = {}) {
  const rootDir = path.resolve(options.rootDir ?? projectDir);
  const stateRoot = path.resolve(options.stateRoot ?? path.join(rootDir, 'state'));
  const v9Dir = path.join(stateRoot, 'v9');
  const cfg = loadRuntimeConfig(rootDir);
  const expectedUid = String(cfg?.account?.uid || '').trim();
  const acctLabel = String(cfg?.account?.label || cfg?.account?.profile || 'sandbox').trim() || 'sandbox';

  const [rawSnap, navLedger, activeGenome, v9Positions, v9Trades, eqHistory] = await Promise.all([
    readJsonOpt(path.join(stateRoot, 'live_snapshot.json')),
    readJsonOpt(path.join(stateRoot, 'nav_ledger.json')),
    readJsonOpt(path.join(v9Dir, 'active_genome.json')),
    readJsonOpt(path.join(v9Dir, 'positions.json')),
    readJsonlOpt(path.join(v9Dir, 'trades.jsonl')),
    readJsonlOpt(path.join(stateRoot, 'equity_history.jsonl')),
  ]);

  const snapUid = String(rawSnap?.accountUid || '').trim();
  const wrongAccount = Boolean(expectedUid && snapUid && snapUid !== expectedUid);
  const snapshot = wrongAccount ? null : rawSnap;
  const cap = snapshot?.capitalSnapshot;
  const trading = snapshot?.balanceRaw?.trading;
  const totalEqUsd = number(cap?.totalEqUsd ?? trading?.totalEq ?? navLedger?.lastTotalEqUsd);

  const unitNav = number(navLedger?.unitNav ?? cap?.unitNav) ?? 1.0;
  const peakUnitNav = number(navLedger?.peakUnitNav ?? cap?.peakUnitNav) ?? unitNav;
  const ddPct = number(navLedger?.ddPct) ?? (peakUnitNav > 0 ? Math.max(0, (1 - unitNav / peakUnitNav) * 100) : 0);
  const twrPct = (unitNav - 1) * 100;

  const closedTrades = snapshot?.closedTrades ?? snapshot?.positionsHistory ?? v9Trades;
  const pnls = asList(closedTrades)
    .map((t) => number(t.netPnl ?? t.realizedPnlUsd ?? t.realizedPnl ?? t.pnl))
    .filter((v) => v !== null);
  const wins = pnls.filter((p) => p > 0);
  const losses = pnls.filter((p) => p < 0);
  const grossGain = wins.reduce((s, p) => s + p, 0);
  const grossLoss = -losses.reduce((s, p) => s + p, 0);

  const positions = Array.isArray(v9Positions) && v9Positions.length > 0
    ? v9Positions.map((p) => ({
        kind: 'SWAP',
        instId: p.instId,
        side: String(p.side || 'long').toUpperCase(),
        sz: number(p.contracts),
        lever: number(p.leverage),
        avgPx: number(p.entryPx),
        markPx: number(p.markPx),
        marginUsd: number(p.marginUsd),
        notionalUsd: number(p.contracts) && number(p.markPx) ? number(p.contracts) * number(p.markPx) : null,
        uplUsd: number(p.uplUsd),
        liqPx: number(p.liqPx),
        stopOrders: p.currentSlPx ? [{ triggerPx: number(p.currentSlPx), triggerBasis: 'mark', state: 'live' }] : [],
      }))
    : [];

  return {
    meta: {
      schemaVersion: 'v10.0',
      accountLabel: acctLabel,
      uid: snapUid || (expectedUid || null),
      status: String(cfg?.autonomous?.executionMode || 'paused').toUpperCase(),
      genomeId: activeGenome?.genomeId ?? 'v10.0_MultiHorizon_Runner',
      asOf: snapshot?.asOf ?? snapshot?.writtenAtMs ?? Date.now(),
      snapshotCode: wrongAccount ? 'ACCOUNT_UID_MISMATCH' : (snapshot ? 'OK' : 'NO_LOCAL_SNAPSHOT'),
      snapshotOk: Boolean(snapshot) && !wrongAccount,
      errors: [],
    },
    account: {
      totalEqUsd,
      uplUsd: number(trading?.uplUsd),
      currencies: {},
    },
    nav: { unitNav, peakUnitNav, ddPct, twrPct },
    history: eqHistory.map((r) => ({
      ts: number(r.ts ?? Date.parse(r.iso || '')),
      totalEqUsd: number(r.totalEqUsd),
      combinedEqUsd: number(r.totalEqUsd),
      unitNav: number(r.unitNav),
      ddPct: number(r.ddPct),
    })).filter((r) => r.ts !== null),
    positions,
    openOrders: asList(snapshot?.openOrders),
    closedTrades: asList(closedTrades),
    recentFills: asList(snapshot?.recentFills),
    stats: {
      wins: wins.length,
      losses: losses.length,
      breakevens: pnls.length - wins.length - losses.length,
      profitFactor: grossLoss > 0 ? grossGain / grossLoss : null,
      winRatePct: wins.length + losses.length > 0 ? (100 * wins.length) / (wins.length + losses.length) : null,
    },
  };
}

export function createDashboardServer(options = {}) {
  const htmlPath = path.join(dashboardDir, 'index.html');
  return http.createServer(async (req, res) => {
    const send = (status, type, body) => {
      res.writeHead(status, { 'Content-Type': `${type}; charset=utf-8`, 'Cache-Control': 'no-store' });
      res.end(req.method === 'HEAD' ? undefined : body);
    };
    try {
      const route = new URL(req.url, 'http://localhost').pathname;
      if (!['GET', 'HEAD'].includes(req.method)) return send(405, 'text/plain', 'Method not allowed');
      if (route === '/' || route === '/index.html') return send(200, 'text/html', await readFile(htmlPath));
      if (route === '/api/dashboard' || route === '/snapshot.json') {
        return send(200, 'application/json', JSON.stringify(await fetchDashboardData(options)));
      }
      return send(404, 'text/plain', 'Not found');
    } catch (err) {
      return send(500, 'application/json', JSON.stringify({ error: err.message }));
    }
  });
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  if (process.argv.includes('--snapshot-only')) {
    console.log(JSON.stringify(await fetchDashboardData()));
  } else {
    const port = Number(process.env.DASHBOARD_PORT ?? process.env.PORT ?? 3888);
    const host = process.env.DASHBOARD_HOST ?? '127.0.0.1';
    createDashboardServer().listen(port, host, () => {
      console.log(`AETHER-V10 read-only dashboard at http://${host}:${port}`);
    });
  }
}
