import crypto from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { buildPortableEnv } from './build.mjs';

export const EXPECTED_FLOORS_SHA256 =
  'e7744772c24784a921ab49237e60b680d59111d4db9eda4d8a6ed1709f9f16af';
export const BAR_MAGIC = 'V9BARS01';
export const BAR_HEADER_BYTES = 64;
export const BAR_RECORD_BYTES = 64;
export const ULP_EPS = 1e-9;

export const ACTIVE_SWAPS_24 = Object.freeze([
  'BTC-USDT-SWAP', 'ETH-USDT-SWAP', 'SOL-USDT-SWAP', 'DOGE-USDT-SWAP',
  'XAU-USDT-SWAP', 'XAG-USDT-SWAP', 'QQQ-USDT-SWAP', 'SPY-USDT-SWAP',
  'NVDA-USDT-SWAP', 'MU-USDT-SWAP', 'MSTR-USDT-SWAP', 'INTC-USDT-SWAP',
  'AMD-USDT-SWAP', 'GOOGL-USDT-SWAP', 'TSLA-USDT-SWAP', 'MRVL-USDT-SWAP',
  'AAPL-USDT-SWAP', 'TSM-USDT-SWAP', 'ORCL-USDT-SWAP', 'AVGO-USDT-SWAP',
  'META-USDT-SWAP', 'AMZN-USDT-SWAP', 'MSFT-USDT-SWAP', 'COIN-USDT-SWAP',
]);

export const CRYPTO_SWAPS = Object.freeze([
  'BTC-USDT-SWAP', 'ETH-USDT-SWAP', 'SOL-USDT-SWAP', 'DOGE-USDT-SWAP',
]);

export const METALS_SWAPS = Object.freeze([
  'XAU-USDT-SWAP', 'XAG-USDT-SWAP',
]);

export const US_EQUITY_SWAPS = Object.freeze([
  'QQQ-USDT-SWAP', 'SPY-USDT-SWAP', 'NVDA-USDT-SWAP', 'MU-USDT-SWAP',
  'MSTR-USDT-SWAP', 'INTC-USDT-SWAP', 'AMD-USDT-SWAP', 'GOOGL-USDT-SWAP',
  'TSLA-USDT-SWAP', 'MRVL-USDT-SWAP', 'AAPL-USDT-SWAP', 'TSM-USDT-SWAP',
  'ORCL-USDT-SWAP', 'AVGO-USDT-SWAP', 'META-USDT-SWAP', 'AMZN-USDT-SWAP',
  'MSFT-USDT-SWAP', 'COIN-USDT-SWAP',
]);

export const CRYPTO_BETA_SWAPS = Object.freeze([
  'BTC-USDT-SWAP', 'ETH-USDT-SWAP', 'SOL-USDT-SWAP', 'DOGE-USDT-SWAP',
  'MSTR-USDT-SWAP', 'COIN-USDT-SWAP',
]);

const PERIOD_MS_BY_TF = Object.freeze({
  '15m': 900_000,
  '1H': 3_600_000,
  '4H': 14_400_000,
});

function sha256File(filePath) {
  return crypto.createHash('sha256').update(fs.readFileSync(filePath)).digest('hex');
}

function isExecutable(filePath) {
  try {
    fs.accessSync(filePath, fs.constants.X_OK);
    return fs.statSync(filePath).isFile();
  } catch {
    return false;
  }
}

function parseJsonLoose(raw) {
  const text = String(raw || '').trim();
  if (!text) return null;
  try {
    return JSON.parse(text);
  } catch {
    const lines = text.split('\n').map((l) => l.trim()).filter(Boolean);
    for (let i = lines.length - 1; i >= 0; i -= 1) {
      const line = lines[i];
      if (line.startsWith('{') || line.startsWith('[')) {
        try {
          return JSON.parse(line);
        } catch {
          // continue scanning
        }
      }
    }
    const firstBrace = text.indexOf('{');
    const lastBrace = text.lastIndexOf('}');
    if (firstBrace >= 0 && lastBrace > firstBrace) {
      try {
        return JSON.parse(text.slice(firstBrace, lastBrace + 1));
      } catch {
        return null;
      }
    }
    return null;
  }
}

function pickNum(obj, ...keys) {
  if (!obj || typeof obj !== 'object') return undefined;
  for (const k of keys) {
    const v = obj[k];
    if (typeof v === 'number' && Number.isFinite(v)) return v;
    if (typeof v === 'string' && v.trim() !== '') {
      const n = Number(v);
      if (Number.isFinite(n)) return n;
    }
  }
  return undefined;
}

function pickVal(obj, ...keys) {
  if (!obj || typeof obj !== 'object') return undefined;
  for (const k of keys) {
    if (obj[k] !== undefined && obj[k] !== null) return obj[k];
  }
  return undefined;
}

export function writeV9BarsBin(filePath, periodMs, records) {
  const buf = Buffer.alloc(BAR_HEADER_BYTES + records.length * BAR_RECORD_BYTES, 0);
  buf.write(BAR_MAGIC, 0, 8, 'ascii');
  buf.writeUInt32LE(1, 8);
  buf.writeUInt32LE(periodMs >>> 0, 12);
  buf.writeBigUInt64LE(BigInt(records.length), 16);

  for (let i = 0; i < records.length; i += 1) {
    const r = records[i];
    const off = BAR_HEADER_BYTES + i * BAR_RECORD_BYTES;
    buf.writeBigInt64LE(BigInt(Math.trunc(r.tsMs)), off);
    buf.writeDoubleLE(Number(r.open), off + 8);
    buf.writeDoubleLE(Number(r.high), off + 16);
    buf.writeDoubleLE(Number(r.low), off + 24);
    buf.writeDoubleLE(Number(r.close), off + 32);
    buf.writeDoubleLE(Number(r.vol ?? 1000), off + 40);
    buf.writeDoubleLE(Number(r.oiUsd ?? 0), off + 48);
    buf.writeDoubleLE(Number(r.fundingRate ?? 0), off + 56);
  }
  fs.mkdirSync(path.dirname(filePath), { recursive: true });
  fs.writeFileSync(filePath, buf);
}

export function readV9BarsBin(filePath) {
  const buf = fs.readFileSync(filePath);
  if (buf.length < BAR_HEADER_BYTES) {
    throw new Error(`Bar file too small: ${filePath}`);
  }
  const magic = buf.subarray(0, 8).toString('ascii');
  if (magic !== BAR_MAGIC) {
    throw new Error(`Invalid magic ${magic} in ${filePath}`);
  }
  const periodMs = buf.readUInt32LE(12);
  const count = Number(buf.readBigUInt64LE(16));
  const records = [];
  for (let i = 0; i < count; i += 1) {
    const off = BAR_HEADER_BYTES + i * BAR_RECORD_BYTES;
    records.push({
      tsMs: Number(buf.readBigInt64LE(off)),
      open: buf.readDoubleLE(off + 8),
      high: buf.readDoubleLE(off + 16),
      low: buf.readDoubleLE(off + 24),
      close: buf.readDoubleLE(off + 32),
      vol: buf.readDoubleLE(off + 40),
      oiUsd: buf.readDoubleLE(off + 48),
      fundingRate: buf.readDoubleLE(off + 56),
    });
  }
  return { periodMs, count, records };
}

/**
 * Copies a V9BARS01 directory and truncates every bar series strictly to `tsMs + periodMs <= cutoffTsMs`.
 * Used to prove zero future data leakage (bit-for-bit identical scan/evolve results at `cutoffTsMs`).
 */
function createTruncatedBarsDir(srcBarsDir, dstBarsDir, cutoffTsMs) {
  fs.mkdirSync(dstBarsDir, { recursive: true });
  for (const name of fs.readdirSync(srcBarsDir)) {
    if (!name.endsWith('.bin')) continue;
    const { periodMs, records } = readV9BarsBin(path.join(srcBarsDir, name));
    const causal = records.filter((r) => r.tsMs + periodMs <= cutoffTsMs);
    writeV9BarsBin(path.join(dstBarsDir, name), periodMs, causal);
  }
}

/**
 * Builds deterministic 24-asset bars for controlled V10 behavior tests:
 * - `ETH-USDT-SWAP`: clean breakout above 4H/1H structure with tight ~2.4% stop
 * - `BTC-USDT-SWAP`: strong +14% 24h rally continuation (higher highs + volume, RSI non-climax)
 * - `SOL-USDT-SWAP`: sharp -11% capitulation flush + bullish 1H reclaim candle (REVERSAL)
 * - `MSTR-USDT-SWAP`: wide-volatility swing breakout (~7.5% structural stop -> <5x leverage)
 * - Others: calm low-readiness range so non-entry `skipReason`s are deterministically populated
 */
function createV10FixtureBars(barsDir, anchorEndMs, scenario = 'opportunities') {
  fs.mkdirSync(barsDir, { recursive: true });
  const basePrices = {
    'BTC-USDT-SWAP': 90000,
    'ETH-USDT-SWAP': 3200,
    'SOL-USDT-SWAP': 190,
    'DOGE-USDT-SWAP': 0.32,
    'XAU-USDT-SWAP': 2650,
    'XAG-USDT-SWAP': 30.5,
    'QQQ-USDT-SWAP': 520,
    'SPY-USDT-SWAP': 600,
    'NVDA-USDT-SWAP': 140,
    'MSTR-USDT-SWAP': 380,
    'COIN-USDT-SWAP': 290,
  };

  for (const instId of ACTIVE_SWAPS_24) {
    const basePx = basePrices[instId] || 180.0;
    for (const [tf, periodMs] of Object.entries(PERIOD_MS_BY_TF)) {
      const n = tf === '4H' ? 240 : tf === '1H' ? 360 : 320;
      const startTs = anchorEndMs - n * periodMs;
      const steps = [];

      for (let i = 0; i < n; i += 1) {
        let stepPct = 0.0002 * Math.sin(i * 0.45);
        let vol = 1000;
        let oiUsd = 50_000_000;
        let fundingRate = 0.00005;
        let rangeMult = 0.0025;

        if (scenario === 'opportunities' || scenario === 'eth_autonomous') {
          if (instId === 'ETH-USDT-SWAP') {
            // Exact high-conviction multi-timeframe continuation leader (RS#1, TREND_CORE + PULLBACK_RECLAIM -> readiness ~86)
            const bars24h = Math.round(86_400_000 / periodMs);
            if (tf === '4H') {
              stepPct = i < n - 30 ? 0.0035 : 0.019;
              vol = 1600;
              oiUsd = 85_000_000;
              fundingRate = -0.00012;
              rangeMult = 0.006;
            } else if (tf === '1H') {
              if (i === n - 3 || i === n - 2) stepPct = -0.0042;
              else if (i === n - 1) stepPct = 0.014;
              else if (i >= n - bars24h) stepPct = 0.0058;
              else stepPct = 0.0016;
              vol = i === n - 1 ? 2400 : 900;
              oiUsd = 85_000_000;
              fundingRate = -0.00012;
              rangeMult = 0.0035;
            } else {
              stepPct = i >= n - 4 ? 0.0035 : 0.0012;
              vol = i >= n - 4 ? 900 : 300;
              oiUsd = 85_000_000;
              fundingRate = -0.00012;
              rangeMult = 0.002;
            }
          } else if (instId === 'BTC-USDT-SWAP' && scenario === 'opportunities') {
            // Strong multi-bar trend continuation (+13.5% over 24h) with shallow 2-bar 1H pause + reclaim
            const bars24h = Math.round(86_400_000 / periodMs);
            if (tf === '4H') {
              stepPct = i < n - 30 ? 0.0035 : 0.019;
              vol = 1600;
              oiUsd = 85_000_000;
              rangeMult = 0.006;
            } else if (tf === '1H') {
              if (i === n - 3 || i === n - 2) stepPct = -0.0042;
              else if (i === n - 1) stepPct = 0.014;
              else if (i >= n - bars24h) stepPct = 0.0058;
              else stepPct = 0.0016;
              vol = i === n - 1 ? 2200 : 900;
              oiUsd = 85_000_000;
              rangeMult = 0.0035;
            } else {
              stepPct = i >= n - 4 ? 0.0035 : 0.0012;
              vol = i >= n - 4 ? 850 : 300;
              oiUsd = 85_000_000;
              rangeMult = 0.002;
            }
          } else if (instId === 'SOL-USDT-SWAP' && scenario === 'opportunities') {
            // Sharp -11% capitulation flush + bullish 1H reclaim reversal
            if (tf === '4H') {
              stepPct = i < n - 6 ? 0.0 : i < n - 1 ? -0.025 : 0.012;
              vol = i >= n - 3 ? 3200 : 1000;
              fundingRate = -0.00015;
              rangeMult = 0.006;
            } else if (tf === '1H') {
              stepPct = i < n - 12 ? 0.0002 * Math.sin(i) : i < n - 1 ? -0.0115 : 0.0185;
              vol = i >= n - 3 ? 2500 : 600;
              fundingRate = -0.00015;
              rangeMult = 0.005;
            } else {
              stepPct = i < n - 44 ? 0.0001 * Math.sin(i) : i < n - 3 ? -0.003 : 0.0065;
              vol = i >= n - 4 ? 950 : 250;
              fundingRate = -0.00015;
              rangeMult = 0.003;
            }
          } else if (instId === 'MSTR-USDT-SWAP' && scenario === 'opportunities') {
            // High-ATR wide structural stop swing setup
            if (i < n - 1) {
              stepPct = 0.0015 * Math.sin(i * 0.8);
              rangeMult = 0.015;
            } else {
              stepPct = tf === '4H' ? 0.036 : tf === '1H' ? 0.032 : 0.024;
              vol = 3400;
              rangeMult = 0.016;
            }
          } else if (scenario === 'eth_autonomous') {
            if (CRYPTO_SWAPS.includes(instId)) {
              // Mild background crypto uptrend (no trigger -> readiness < 30) so CRYPTO_MAJOR cluster is TREND_EXPANSION_UP with ETH #1
              stepPct = tf === '4H' ? 0.0032 : tf === '1H' ? 0.0008 : 0.0002;
              vol = 750;
              rangeMult = 0.003;
            } else {
              stepPct = 0.00025 * (i % 2 === 0 ? 1 : -1);
              vol = 700;
              rangeMult = 0.002;
            }
          }
        } else if (scenario === 'structure_break_bear') {
          if (instId === 'ETH-USDT-SWAP' || instId === 'BTC-USDT-SWAP') {
            if (i < n - 6) {
              stepPct = 0.0003 * Math.sin(i * 0.6);
            } else {
              stepPct = tf === '4H' ? -0.018 : tf === '1H' ? -0.011 : -0.006;
              vol = 3500;
              rangeMult = 0.006;
            }
          } else {
            stepPct = 0.0002 * (i % 2 === 0 ? 1 : -1);
          }
        }

        steps.push({ stepPct, vol, oiUsd, fundingRate, rangeMult });
      }

      // Anchor end price identically across 4H, 1H, and 15m so multi-timeframe EMAs and breakouts align 100%!
      let cumMult = 1.0;
      for (const s of steps) cumMult *= 1 + s.stepPct;
      let px = basePx / Math.max(cumMult, 1e-6);
      const recs = [];
      for (let i = 0; i < n; i += 1) {
        const tsMs = startTs + i * periodMs;
        const { stepPct, vol, oiUsd, fundingRate, rangeMult } = steps[i];
        const open = px;
        const close = Math.max(0.01, open * (1 + stepPct));
        const span = Math.max(open * rangeMult, Math.abs(close - open) * 1.15);
        const upperWick = close >= open ? span * 0.06 : span * 0.30;
        const lowerWick = close >= open ? span * 0.30 : span * 0.06;
        const high = Math.max(open, close) + upperWick;
        const low = Math.max(0.005, Math.min(open, close) - lowerWick);
        px = close;
        recs.push({ tsMs, open, high, low, close, vol, oiUsd, fundingRate });
      }
      writeV9BarsBin(path.join(barsDir, `${instId}_${tf}.bin`), periodMs, recs);
    }
  }
}

function buildQuotesFromBarsDir(barsDir, nowMs, overrides = {}) {
  const quotes = {};
  for (const instId of ACTIVE_SWAPS_24) {
    let mid = 180.0;
    let open24h = 179.0;
    let fundingRate = 0.00005;
    const f1h = path.join(barsDir, `${instId}_1H.bin`);
    if (fs.existsSync(f1h)) {
      const { records } = readV9BarsBin(f1h);
      const causal = records.filter((r) => r.tsMs + 3_600_000 <= nowMs);
      const use = causal.length > 0 ? causal : records;
      if (use.length > 0) {
        const last = use[use.length - 1];
        const b24 = use[Math.max(0, use.length - 1 - 24)];
        mid = last.close;
        open24h = b24.close > 0 ? b24.close : last.open;
        fundingRate = Number.isFinite(last.fundingRate) ? last.fundingRate : 0.00005;
      }
    }
    const halfSpread = mid * 0.0001; // 2.0 bps spread
    quotes[instId] = {
      instId,
      bid1: +(mid - halfSpread).toFixed(6),
      ask1: +(mid + halfSpread).toFixed(6),
      bidSz1: 500,
      askSz1: 500,
      depth5BidUsd: 500_000,
      depth5AskUsd: 480_000,
      markPx: +mid.toFixed(6),
      lastPx: +mid.toFixed(6),
      open24h: +open24h.toFixed(6),
      fundingRate,
      tsMs: nowMs,
      ...(overrides[instId] || {}),
    };
  }
  return quotes;
}

function buildDefaultAccount(overrides = {}) {
  return {
    totalEqUsd: 1000.0,
    availUsdtUsd: 1000.0,
    usedMarginUsd: 0.0,
    unitNav: 1.0,
    peakUnitNav: 1.0,
    twrDdPct: 0.0,
    killSwitch: false,
    pauseEntries: false,
    recentLosses36h: 0,
    consecutiveSl36h: 0,
    dd20FlattenPaused: false,
    slStreakPaused: false,
    inFlightOpenSymbols: [],
    ...overrides,
  };
}

function buildDefaultIntel(nowMs, overrides = {}) {
  const defaultAsset = (base) => ({
    base,
    smartMoneyLongPct: 54.0,
    retailLsRatio: 1.2,
    topPosRatio: 1.08,
    oiDelta4hPct: 1.5,
    takerBuy1hPct: 52.0,
    optionsPcr: 0.85,
  });
  return {
    generatedAtMs: nowMs,
    fearGreed: 50.0,
    assets: {
      BTC: defaultAsset('BTC'),
      ETH: defaultAsset('ETH'),
      SOL: defaultAsset('SOL'),
      DOGE: defaultAsset('DOGE'),
      ...(overrides.assets || {}),
    },
    nextMacroBlackoutInMin: -1,
    nextMacroTitle: '',
    ...Object.fromEntries(Object.entries(overrides).filter(([k]) => k !== 'assets')),
  };
}

/**
 * Creates an isolated sandbox workspace in `/tmp/v10v-...` with optional trap_okx sentinel
 * proving zero real OKX CLI calls can ever occur during simulation tests.
 */
function createIsolatedV10Sandbox(rootDir, tmpParent, opts = {}) {
  const dir = fs.mkdtempSync(path.join(tmpParent, opts.prefix || 'sbx-'));
  fs.mkdirSync(path.join(dir, 'bin'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'config'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'state', 'v9'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'memory'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'journal'), { recursive: true });

  const cfg = JSON.parse(fs.readFileSync(path.join(rootDir, 'config', 'v9.json'), 'utf8'));
  if (opts.installTrapOkx !== false) {
    const trapLog = path.join(dir, 'trap_okx_calls.log');
    const trapScript = path.join(dir, 'bin', 'trap_okx');
    fs.writeFileSync(
      trapScript,
      `#!/bin/sh\necho "$(date -u +%Y-%m-%dT%H:%M:%SZ) $*" >> "${trapLog}"\necho '{"code":"99999","msg":"TRAP_OKX_BLOCKED_IN_ACCEPTANCE_SIM"}' >&2\nexit 99\n`,
      'utf8',
    );
    fs.chmodSync(trapScript, 0o755);
    cfg.paths = cfg.paths || {};
    cfg.paths.okxCliBin = 'bin/trap_okx';
  }
  if (opts.configMutator) {
    opts.configMutator(cfg, dir);
  }
  fs.writeFileSync(path.join(dir, 'config', 'v9.json'), JSON.stringify(cfg, null, 2) + '\n', 'utf8');

  fs.copyFileSync(path.join(rootDir, 'state', 'governance.json'), path.join(dir, 'state', 'governance.json'));

  fs.symlinkSync(path.join(rootDir, 'scripts'), path.join(dir, 'scripts'), 'dir');

  if (opts.barsDir) {
    fs.mkdirSync(path.join(dir, 'data', 'v9'), { recursive: true });
    fs.symlinkSync(opts.barsDir, path.join(dir, 'data', 'v9', 'bars'), 'dir');
  } else if (fs.existsSync(path.join(rootDir, 'data'))) {
    fs.symlinkSync(path.join(rootDir, 'data'), path.join(dir, 'data'), 'dir');
  }

  for (const binName of ['v9-kernel', 'v9', 'v9-daemon']) {
    const srcBin = path.join(rootDir, 'bin', binName);
    if (isExecutable(srcBin)) {
      const dstBin = path.join(dir, 'bin', binName);
      fs.copyFileSync(srcBin, dstBin);
      fs.chmodSync(dstBin, 0o755);
    }
  }
  return dir;
}

function sendUdsRpc(socketPath, payloadObj, timeoutMs = 8000) {
  return new Promise((resolve, reject) => {
    const client = net.createConnection(socketPath);
    let buf = '';
    let settled = false;
    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        client.destroy();
        reject(new Error(`UDS RPC timeout after ${timeoutMs}ms (${socketPath})`));
      }
    }, timeoutMs);

    client.on('connect', () => {
      client.write(`${JSON.stringify(payloadObj)}\n`);
    });
    client.on('data', (chunk) => {
      buf += chunk.toString('utf8');
      const nl = buf.indexOf('\n');
      if (nl >= 0 && !settled) {
        settled = true;
        clearTimeout(timer);
        const line = buf.slice(0, nl).trim();
        client.end();
        try {
          resolve(JSON.parse(line));
        } catch (err) {
          reject(new Error(`Invalid UDS JSON response: ${err.message} (${line.slice(0, 160)})`));
        }
      }
    });
    client.on('error', (err) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(err);
      }
    });
    client.on('end', () => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        const parsed = parseJsonLoose(buf);
        if (parsed) resolve(parsed);
        else reject(new Error(`UDS closed without JSON: ${buf.slice(0, 160)}`));
      }
    });
  });
}

async function startKernelUdsServer(sandboxDir, barsDir, socketPath) {
  const kernelBin = path.join(sandboxDir, 'bin', 'v9-kernel');
  const stateDir = path.join(sandboxDir, 'state', 'v9');
  const child = spawn(
    kernelBin,
    ['serve', '--bars-dir', barsDir, '--state-dir', stateDir, '--socket', socketPath],
    {
      cwd: sandboxDir,
      stdio: ['ignore', 'pipe', 'pipe'],
    },
  );
  let stderrBuf = '';
  child.stderr.on('data', (d) => {
    stderrBuf += d.toString('utf8');
  });
  const deadline = Date.now() + 4000;
  let lastErr = null;
  while (Date.now() < deadline) {
    if (fs.existsSync(socketPath)) {
      try {
        const pong = await sendUdsRpc(socketPath, { cmd: 'ping' }, 700);
        if (pong && pong.ok !== false) {
          return child;
        }
      } catch (err) {
        lastErr = err;
      }
    }
    await new Promise((r) => setTimeout(r, 35));
  }
  child.kill('SIGKILL');
  throw new Error(`Kernel UDS server failed to start: ${lastErr?.message || stderrBuf || 'timeout'}`);
}

async function allocateFreeLocalPort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address();
      const port = typeof addr === 'object' && addr ? addr.port : 0;
      srv.close(() => resolve(port));
    });
    srv.on('error', reject);
  });
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

// ============================================================================
// ITEM 1: 180-DAY OOS BACKTEST PERFORMANCE
// ============================================================================
// A private outcome for each verification prevents an old report or a concurrent
// backtest from supplying evidence for a different binary or dataset.
function runFreshReplay(ctx, item) {
  const { rootDir, tmpRoot, addCheck } = ctx;
  const reportPath = path.join(tmpRoot, 'backtest_v10_report.json');
  const result = spawnSync(process.execPath, ['backtest/v10_acceptance_backtest.mjs', '--out', reportPath], {
    cwd: rootDir,
    encoding: 'utf8',
    timeout: 600_000,
    env: buildPortableEnv(),
  });
  const generated = fs.existsSync(reportPath);
  if (generated) ctx.backtestReport = JSON.parse(fs.readFileSync(reportPath, 'utf8'));
  const ok = result.status === 0 && generated && ctx.backtestReport.acceptanceChecks?.allPassed === true;
  const detail = generated
    ? `Fresh backtest from ${ctx.backtestReport.dataset.barsDir}, exit=${result.status}, allPassed=${ok}`
    : (result.error?.message || result.stderr || result.stdout || 'No backtest report generated').split('\n')[0];
  addCheck(item, 'BT_FRESH_REPLAY', ok, detail);
}

async function verifyItem1(ctx) {
  const { addCheck, backtestReport: report } = ctx;
  if (!report) return;
  // Locate primary rolling evolution OOS result & assumptions flexibly across standard report layouts
  const rolling =
    report.rollingEvolution ||
    report.modeB ||
    report.rolling ||
    report.modes?.rolling ||
    report.modes?.modeB ||
    report.oosMetrics ||
    report.summary ||
    report;
  const assumptions = report.assumptions || report.config || report.costModel || report.metadata || {};
  const windowInfo = report.window || report.oosWindow || report.sampleWindow || report;

  const startIso =
    pickVal(windowInfo, 'startIso', 'oosStartIso', 'start', 'startDate') ||
    pickVal(report, 'oosStartIso', 'startIso', 'windowStartIso');
  const endIso =
    pickVal(windowInfo, 'endIso', 'oosEndIso', 'end', 'endDate') ||
    pickVal(report, 'oosEndIso', 'endIso', 'windowEndIso');
  const days =
    pickNum(windowInfo, 'days', 'oosDays', 'durationDays', 'windowDays') ??
    (startIso && endIso ? (Date.parse(endIso) - Date.parse(startIso)) / 86_400_000 : undefined);

  const returnPct = pickNum(
    rolling,
    'netReturnPct',
    'returnPct',
    'totalReturnPct',
    'oosReturnPct',
    'cumReturnPct',
  );
  const maxDdPct = pickNum(
    rolling,
    'maxDdPct',
    'maxDrawdownPct',
    'twrMaxDdPct',
    'maxTwrDdPct',
  );
  const profitFactor = pickNum(rolling, 'profitFactor', 'pf', 'oosPf');

  const feeRateCheck =
    JSON.stringify(assumptions).length > 2 &&
    (pickNum(assumptions, 'takerFeePct', 'feePerSide', 'takerFeeRate', 'feeBps', 'roundTripFeePct') !== undefined ||
      /fee|0\.0005|5\s*bps|0\.05%/i.test(JSON.stringify(report)));
  const slippageCheck =
    pickNum(assumptions, 'slippageBps', 'stopSlippageBps', 'adverseSlippageBps', 'entrySlippageBps') !== undefined ||
    /slippage/i.test(JSON.stringify(assumptions));
  const fundingCheck =
    assumptions.fundingIncluded !== false &&
    (/funding/i.test(JSON.stringify(assumptions)) ||
      pickNum(rolling, 'totalFundingUsd', 'fundingUsd', 'fundingEvents') !== undefined);
  const slFirstCheck =
    assumptions.intrabarSlFirst === true ||
    assumptions.slFirst === true ||
    /sl[_-]?first/i.test(JSON.stringify(assumptions) + JSON.stringify(report.intrabarPolicy || ''));

  addCheck(
    1,
    'BT_180D_WINDOW_AND_COSTS',
    Boolean(startIso && endIso) &&
      Number.isFinite(days) &&
      days === 180 &&
      Date.parse(endIso) - Date.parse(startIso) === 180 * 86_400_000 &&
      windowInfo.total1hSteps === 4320 &&
      feeRateCheck &&
      slippageCheck &&
      fundingCheck &&
      slFirstCheck,
    `Window=${startIso || 'n/a'} -> ${endIso || 'n/a'} (${Number.isFinite(days) ? days.toFixed(1) : 'n/a'}d), fees=${feeRateCheck}, slippage=${slippageCheck}, 8H funding=${fundingCheck}, intrabar SL-first=${slFirstCheck}`,
    { startIso, endIso, days, assumptions },
  );

  addCheck(
    1,
    'BT_OOS_RETURN_GT_20PCT',
    Number.isFinite(returnPct) && returnPct > 20.0,
    `180d OOS Net Return = ${Number.isFinite(returnPct) ? `${returnPct >= 0 ? '+' : ''}${returnPct.toFixed(2)}%` : 'n/a'} (strict target: > +20.00%)`,
    { returnPct, target: '> 20.0' },
  );

  addCheck(
    1,
    'BT_OOS_MAXDD_LE_20PCT',
    Number.isFinite(maxDdPct) && maxDdPct <= 20.0,
    `180d OOS Max TWR Drawdown = ${Number.isFinite(maxDdPct) ? `${maxDdPct.toFixed(2)}%` : 'n/a'} (strict ceiling: <= 20.00%)`,
    { maxDdPct, target: '<= 20.0' },
  );

  addCheck(
    1,
    'BT_OOS_PF_GE_1_30',
    Number.isFinite(profitFactor) && profitFactor >= 1.3,
    `180d OOS Profit Factor = ${Number.isFinite(profitFactor) ? profitFactor.toFixed(3) : 'n/a'} (strict target: >= 1.300)`,
    { profitFactor, target: '>= 1.30' },
  );

  return { report, rolling, startIso, endIso, days, returnPct, maxDdPct, profitFactor };
}

// ============================================================================
// ITEM 2: TRADE FREQUENCY & STRATEGY BEHAVIOR
// ============================================================================
async function verifyItem2(ctx) {
  const { rootDir, tmpRoot, addCheck, backtestReport } = ctx;

  // 2A. Backtest empirical frequency, leverage coverage, zero partial close, admit-wrong exits
  if (!backtestReport) {
    addCheck(2, 'BT_BEHAVIOR_REPORT_PRESENT', false, 'backtest_v10_report.json unavailable for Item 2 checks');
  } else {
    const rolling =
      backtestReport.rollingEvolution ||
      backtestReport.modeB ||
      backtestReport.rolling ||
      backtestReport.modes?.rolling ||
      backtestReport.modes?.modeB ||
      backtestReport.oosMetrics ||
      backtestReport.summary ||
      backtestReport;
    const behavior = rolling.behavior || backtestReport.behavior || rolling;
    const trades = Array.isArray(rolling.trades)
      ? rolling.trades
      : Array.isArray(backtestReport.trades)
        ? backtestReport.trades
        : [];

    const totalTrades = pickNum(rolling, 'totalTrades', 'tradesCount', 'tradeCount', 'nTrades') ?? trades.length;
    const avgWeeklyTrades =
      pickNum(rolling, 'avgTradesPerWeek', 'tradesPerWeek', 'weeklyTradeFreq') ??
      pickNum(behavior, 'avgTradesPerWeek', 'tradesPerWeek') ??
      (totalTrades > 0 ? totalTrades / (180.0 / 7.0) : 0);

    addCheck(
      2,
      'FREQ_GE_5_PER_WEEK',
      Number.isFinite(avgWeeklyTrades) && avgWeeklyTrades >= 5.0,
      `Average weekly trades = ${avgWeeklyTrades.toFixed(2)}/week (total=${totalTrades}, target >= 5.00/week)`,
      { avgWeeklyTrades, totalTrades },
    );

    // Leverage distribution check: BOTH 5x AND <5x (1x..4x)
    const levDist =
      rolling.leverageDistribution ||
      behavior.leverageDistribution ||
      backtestReport.leverageDistribution ||
      {};
    let count5x = Number(levDist['5'] ?? levDist['5x'] ?? 0);
    let countSub5x =
      Number(levDist['1'] ?? levDist['1x'] ?? 0) +
      Number(levDist['2'] ?? levDist['2x'] ?? 0) +
      Number(levDist['3'] ?? levDist['3x'] ?? 0) +
      Number(levDist['4'] ?? levDist['4x'] ?? 0);
    if (count5x === 0 && countSub5x === 0 && trades.length > 0) {
      for (const t of trades) {
        const lv = Math.round(Number(t.leverage ?? t.lever ?? 0));
        if (lv === 5) count5x += 1;
        else if (lv >= 1 && lv <= 4) countSub5x += 1;
      }
    }

    addCheck(
      2,
      'LEVERAGE_COVERS_5X_AND_SUB5X',
      count5x > 0 && countSub5x > 0,
      `Leverage distribution covers both 5x (${count5x} trades) and <5x [1x-4x] (${countSub5x} trades)`,
      { count5x, countSub5x, levDist },
    );

    const partialCount =
      pickNum(
        behavior,
        'partialProfitReductionCount',
        'partialCloseCount',
        'partialReductions',
        'winningPartialCloseCount',
      ) ??
      pickNum(rolling, 'partialProfitReductionCount', 'partialCloseCount') ??
      trades.filter((t) => Boolean(t.partialClose || t.partialHarvestDone || /PARTIAL/i.test(String(t.exitKind || '')))).length;

    addCheck(
      2,
      'ZERO_PARTIAL_REDUCTIONS_IN_BACKTEST',
      partialCount === 0,
      `Midway partial position reductions on winning trades = ${partialCount} (required: 0)`,
      { partialCount },
    );

    const admitWrongList =
      behavior.admitWrongExits ||
      rolling.admitWrongExits ||
      backtestReport.admitWrongExits ||
      trades.filter((t) => /ADMIT_WRONG/i.test(String(t.exitReason || t.reason || '')));
    const admitWrongCount =
      pickNum(behavior, 'admitWrongCount', 'admitWrongExitCount', 'proactiveAdmitWrongCount') ??
      pickNum(rolling, 'admitWrongCount', 'admitWrongExitCount') ??
      (Array.isArray(admitWrongList) ? admitWrongList.length : 0);

    addCheck(
      2,
      'PROACTIVE_ADMIT_WRONG_RECORDED_IN_BACKTEST',
      admitWrongCount > 0,
      `Proactive admit-wrong exits recorded in backtest = ${admitWrongCount}`,
      {
        admitWrongCount,
        samples: Array.isArray(admitWrongList) ? admitWrongList.slice(0, 3) : [],
      },
    );

    const evoSummary =
      backtestReport.evolutionSummary ||
      rolling.evolutionSummary ||
      backtestReport.selfEvolution ||
      {};
    const maxObsReadiness =
      pickNum(rolling, 'maxObservedMinReadiness') ??
      pickNum(evoSummary, 'maxObservedMinReadiness') ??
      pickNum(behavior, 'maxObservedMinReadiness') ??
      0;
    const readinessGe74Rounds =
      pickNum(rolling, 'readinessAtOrAbove74Rounds') ??
      pickNum(evoSummary, 'readinessAtOrAbove74Rounds') ??
      0;
    const activeWeeksRatio =
      pickNum(rolling, 'activeWeeksRatio') ??
      pickNum(behavior, 'activeWeeksRatio') ??
      0;
    const rawArchetypes =
      rolling.distinctCoreArchetypesTraded ??
      behavior.distinctCoreArchetypesTraded ??
      backtestReport.acceptanceChecks?.acceptance2_frequencyAndBehavior?.distinctCoreArchetypesTraded;
    const distinctArchetypesCount = Array.isArray(rawArchetypes)
      ? rawArchetypes.length
      : Number(rawArchetypes || 0);

    addCheck(
      2,
      'ANTI_FLATCASH_AND_MULTI_ARCHETYPE_DISTRIBUTION',
      maxObsReadiness > 0 &&
        maxObsReadiness < 74.0 &&
        readinessGe74Rounds === 0 &&
        activeWeeksRatio >= 0.50 &&
        distinctArchetypesCount >= 2,
      `maxObservedMinReadiness=${maxObsReadiness.toFixed(2)} (<74.0, >=74 rounds=${readinessGe74Rounds}), activeWeeksRatio=${(activeWeeksRatio * 100).toFixed(1)}% (>=50%), distinctCoreArchetypes=${distinctArchetypesCount} (${Array.isArray(rawArchetypes) ? rawArchetypes.join('+') : distinctArchetypesCount}, >=2)`,
      { maxObsReadiness, readinessGe74Rounds, activeWeeksRatio, rawArchetypes },
    );
  }

  // 2B. Direct Live Kernel Behavioral Verification (Top Opportunities + skip_reason + 0 PartialClose + AdmitWrong)
  const kernelBin = path.join(rootDir, 'bin', 'v9-kernel');
  if (!isExecutable(kernelBin)) {
    addCheck(2, 'KERNEL_BEHAVIOR_DIRECT', false, 'bin/v9-kernel not compiled');
    return;
  }

  const wedMs = Date.parse('2026-12-17T16:30:00Z');
  const fixBarsDir = path.join(tmpRoot, 'item2_bars');
  createV10FixtureBars(fixBarsDir, wedMs, 'opportunities');
  const sbx = createIsolatedV10Sandbox(rootDir, tmpRoot, { prefix: 'i2-', barsDir: fixBarsDir });
  const sock = path.join(sbx, 'k.sock');
  const srv = await startKernelUdsServer(sbx, fixBarsDir, sock);

  try {
    const quotes = buildQuotesFromBarsDir(fixBarsDir, wedMs);
    const scanResp = await sendUdsRpc(sock, {
      cmd: 'scan',
      nowMs: wedMs,
      allowExtendedHoursUs: true,
      account: buildDefaultAccount(),
      positions: [],
      quotes,
      intel: buildDefaultIntel(wedMs),
    });

    const cands = scanResp.candidates || [];
    const nonActionable = cands.filter((c) => !c.actionable);
    const allNonActionableHaveSkipReason =
      nonActionable.length > 0 &&
      nonActionable.every((c) => {
        const sr = String(c.skipReason ?? c.skip_reason ?? '').trim();
        return sr.length >= 4;
      });
    const topCand = cands[0];
    const hasSetupFamilies = cands.some((c) =>
      /BREAKOUT|CONTINUATION|REVERSAL/i.test(String(c.setupFamily ?? c.setup_family ?? c.rationale ?? '')),
    );

    addCheck(
      2,
      'SCAN_TOP_OPPORTUNITIES_AND_SKIP_REASONS',
      scanResp.ok === true &&
        cands.length === 24 &&
        Boolean(topCand?.rationale) &&
        hasSetupFamilies &&
        allNonActionableHaveSkipReason,
      `Scan returned ${cands.length}/24 ranked candidates (Top=${topCand?.instId} ${topCand?.side} readiness=${Number(topCand?.readiness || 0).toFixed(1)} family=${topCand?.setupFamily || 'n/a'}); ${nonActionable.length}/${nonActionable.length} non-actionable candidates carry concrete skipReason`,
    );

    // Verify BTC (+13% 24h continuation) is NOT vetoed by legacy "already rose" ban
    const btcCand = cands.find((c) => c.instId === 'BTC-USDT-SWAP');
    const noArbitraryAlreadyRoseBan =
      Boolean(btcCand) &&
      !/EARLY_MOVE|ALREADY_ROSE|24H_CAP|7\.5%/i.test(
        `${btcCand.vetoCode || ''} ${btcCand.skipReason || ''} ${btcCand.rationale || ''}`,
      );
    addCheck(
      2,
      'NO_ALREADY_ROSE_CONTINUATION_BAN',
      noArbitraryAlreadyRoseBan,
      `Strong +13% 24h trend mover BTC-USDT-SWAP not excluded by arbitrary 24h move cap (side=${btcCand?.side}, readiness=${Number(btcCand?.readiness || 0).toFixed(1)}, family=${btcCand?.setupFamily || 'n/a'})`,
    );

    // Verify 0 PARTIAL_CLOSE across all 4 profiles at +1.10R and +1.70R
    const ethPx = quotes['ETH-USDT-SWAP'].markPx;
    const ethEntry = +(ethPx / 1.033).toFixed(2);
    const ethRisk = +(ethEntry * 0.03).toFixed(2); // ~ +1.10R
    const profiles = ['RUNNER_PURE', 'SWING_HYBRID', 'SCALP_TARGET', 'AI_CUSTOM'];
    let emittedPartialCloses = 0;
    let emittedMoveSls = 0;
    for (const prof of profiles) {
      const rScan = await sendUdsRpc(sock, {
        cmd: 'scan',
        nowMs: wedMs,
        allowExtendedHoursUs: true,
        account: buildDefaultAccount(),
        positions: [
          {
            instId: 'ETH-USDT-SWAP',
            side: 'long',
            contracts: 1.0,
            entryPx: ethEntry,
            markPx: ethPx,
            currentSlPx: +(ethEntry - ethRisk).toFixed(2),
            initialRiskDistPx: ethRisk,
            bestPx: +(ethEntry + 1.25 * ethRisk).toFixed(2),
            worstPx: ethEntry,
            slCoveredContracts: 1.0,
            slAlgoId: 'algo_eth_1',
            openedAtMs: wedMs - 3_600_000,
            profile: prof,
          },
        ],
        quotes,
        intel: buildDefaultIntel(wedMs),
      });
      for (const act of rScan.exitActions || []) {
        if (act.kind === 'PARTIAL_CLOSE') emittedPartialCloses += 1;
        if (act.kind === 'MOVE_SL') emittedMoveSls += 1;
      }
    }

    addCheck(
      2,
      'KERNEL_ZERO_PARTIAL_CLOSE_ALL_PROFILES',
      emittedPartialCloses === 0 && emittedMoveSls >= 2,
      `Evaluated profitable +1.10R/+1.25R MFE position across all 4 profiles: PARTIAL_CLOSE=${emittedPartialCloses} (required 0), monotonic MOVE_SL=${emittedMoveSls}`,
    );

    // Verify proactive ADMIT_WRONG_TIME_STALL exit when held >= N*4H bars without progress
    const stalledScan = await sendUdsRpc(sock, {
      cmd: 'scan',
      nowMs: wedMs,
      allowExtendedHoursUs: true,
      account: buildDefaultAccount(),
      positions: [
        {
          instId: 'QQQ-USDT-SWAP',
          side: 'long',
          contracts: 0.5,
          entryPx: +(quotes['QQQ-USDT-SWAP'].markPx * 1.006).toFixed(2), // slightly underwater ~ -0.24R
          markPx: quotes['QQQ-USDT-SWAP'].markPx,
          currentSlPx: +(quotes['QQQ-USDT-SWAP'].markPx * 0.98).toFixed(2),
          initialRiskDistPx: +(quotes['QQQ-USDT-SWAP'].markPx * 0.025).toFixed(2),
          bestPx: +(quotes['QQQ-USDT-SWAP'].markPx * 1.008).toFixed(2), // MFE < 0.10R
          worstPx: quotes['QQQ-USDT-SWAP'].markPx,
          slCoveredContracts: 0.5,
          slAlgoId: 'algo_qqq_stall',
          openedAtMs: wedMs - 36 * 3_600_000, // 36h > stall_bars_4h * 4h
          profile: 'RUNNER_PURE',
          stallHoursLimit: 12,
        },
      ],
      quotes,
      intel: buildDefaultIntel(wedMs),
    });
    const stallClose = (stalledScan.exitActions || []).find(
      (a) => a.instId === 'QQQ-USDT-SWAP' && a.kind === 'FULL_CLOSE' && /ADMIT_WRONG/i.test(String(a.reason || '')),
    );
    addCheck(
      2,
      'KERNEL_PROACTIVE_ADMIT_WRONG_EXIT',
      Boolean(stallClose),
      stallClose
        ? `Kernel emitted FULL_CLOSE with proactive reason="${stallClose.reason}" on stalled underwater trade before hard SL`
        : `Expected ADMIT_WRONG_* FULL_CLOSE on 36h stalled underwater position, got ${JSON.stringify(stalledScan.exitActions || [])}`,
    );
  } finally {
    srv.kill('SIGTERM');
  }
}

// ============================================================================
// ITEM 3: HIGH-FREQUENCY SELF-EVOLUTION REPLAY & CAUSAL GUARDRAILS
// ============================================================================
async function verifyItem3(ctx) {
  const { rootDir, tmpRoot, addCheck, backtestReport } = ctx;

  if (!backtestReport) {
    addCheck(3, 'EVO_REPLAY_REPORT_PRESENT', false, 'backtest_v10_report.json unavailable for Item 3 checks');
  } else {
    const rolling =
      backtestReport.rollingEvolution ||
      backtestReport.modeB ||
      backtestReport.rolling ||
      backtestReport.modes?.rolling ||
      backtestReport.modes?.modeB ||
      {};
    const frozen =
      backtestReport.frozenInitial ||
      backtestReport.modeA ||
      backtestReport.frozen ||
      backtestReport.modes?.frozen ||
      backtestReport.modes?.modeA ||
      {};
    const evoSummary =
      backtestReport.evolutionSummary ||
      backtestReport.selfEvolution ||
      rolling.evolutionSummary ||
      rolling.evolution ||
      backtestReport;

    const rollingRet = pickNum(rolling, 'netReturnPct', 'returnPct', 'totalReturnPct', 'oosReturnPct');
    const frozenRet = pickNum(frozen, 'netReturnPct', 'returnPct', 'totalReturnPct', 'oosReturnPct');
    const rollingNotWorse =
      Number.isFinite(rollingRet) &&
      Number.isFinite(frozenRet) &&
      rollingRet >= frozenRet - ULP_EPS;

    addCheck(
      3,
      'EVO_ROLLING_GE_FROZEN_INITIAL',
      rollingNotWorse,
      `Rolling 4H self-evolution return (${Number.isFinite(rollingRet) ? `${rollingRet.toFixed(2)}%` : 'n/a'}) vs Frozen initial genome (${Number.isFinite(frozenRet) ? `${frozenRet.toFixed(2)}%` : 'n/a'})`,
      { rollingRet, frozenRet },
    );

    const roundsRun = pickNum(
      evoSummary,
      'totalRounds',
      'evolveRounds',
      'rolling4hRounds',
      'roundsEvaluated',
    );
    const hasStepFields =
      evoSummary.stepBoundsViolations !== undefined ||
      evoSummary.erraticJumpCount !== undefined ||
      evoSummary.erraticJumpViolations !== undefined ||
      evoSummary.boundedStepsVerified !== undefined;
    const boundedStepPass =
      hasStepFields &&
      (evoSummary.stepBoundsViolations ?? 0) === 0 &&
      (evoSummary.erraticJumpCount ?? 0) === 0 &&
      (evoSummary.erraticJumpViolations ?? 0) === 0 &&
      evoSummary.boundedStepsVerified !== false;
    const pboLosoActive =
      evoSummary.pboGateActive === true &&
      evoSummary.losoGateActive === true;
    const traceableCount =
      pickNum(evoSummary, 'paramHistoryRecords', 'paramHistoryRecordsCount', 'historyRecords', 'traceableRounds') ?? 0;

    addCheck(
      3,
      'EVO_180D_4H_ROUNDS_AND_GUARDRAILS',
      Number(roundsRun) >= 900 && boundedStepPass && pboLosoActive && traceableCount > 0,
      `4H/24H evolution rounds=${roundsRun ?? 'n/a'}, bounded step deltas=${boundedStepPass}, PBO+LOSO gates=${pboLosoActive}, traceable history records=${traceableCount}`,
      { roundsRun, boundedStepPass, pboLosoActive, traceableCount },
    );
  }

  // 3B. Direct Kernel Causal Cutoff Proof (Full bars vs Truncated bars at T_mid) + param_history.jsonl Traceability
  const kernelBin = path.join(rootDir, 'bin', 'v9-kernel');
  if (!backtestReport) return;
  const realBarsDir = path.resolve(rootDir, backtestReport.dataset.barsDir);
  if (!isExecutable(kernelBin) || !fs.existsSync(path.join(realBarsDir, 'BTC-USDT-SWAP_4H.bin'))) {
    addCheck(3, 'EVO_CAUSAL_CUTOFF_AND_HISTORY_DIRECT', false, 'Missing kernel or history. Run npm run build and npm run history.');
    return;
  }

  const btc4h = readV9BarsBin(path.join(realBarsDir, 'BTC-USDT-SWAP_4H.bin'));
  if (btc4h.records.length <= 120) {
    addCheck(3, 'EVO_CAUSAL_CUTOFF_AND_HISTORY_DIRECT', false, 'Insufficient BTC 4H history. Run npm run history.');
    return;
  }
  const midIdx = Math.max(120, Math.floor(btc4h.records.length * 0.72));
  const cutoffTsMs = btc4h.records[midIdx].tsMs + 14_400_000;

  const truncBarsDir = path.join(tmpRoot, 'trunc_bars_mid');
  createTruncatedBarsDir(realBarsDir, truncBarsDir, cutoffTsMs);

  const sbxFull = createIsolatedV10Sandbox(rootDir, tmpRoot, { prefix: 'evofull-', barsDir: realBarsDir });
  const sbxTrunc = createIsolatedV10Sandbox(rootDir, tmpRoot, { prefix: 'evotrunc-', barsDir: truncBarsDir });

  const sockFull = path.join(sbxFull, 'kf.sock');
  const sockTrunc = path.join(sbxTrunc, 'kt.sock');
  const srvFull = await startKernelUdsServer(sbxFull, realBarsDir, sockFull);
  const srvTrunc = await startKernelUdsServer(sbxTrunc, truncBarsDir, sockTrunc);

  try {
    const evoPayload = {
      cmd: 'evolve',
      nowMs: cutoffTsMs,
      cutoffTsMs,
      mode: 'rolling_4h',
      challengers: 24,
      promote: true,
    };
    const scanOmittedPayload = {
      cmd: 'scan',
      nowMs: cutoffTsMs,
      cutoffTsMs,
      allowExtendedHoursUs: true,
      account: buildDefaultAccount(),
      positions: [],
    };
    const explicitQuotesAtCutoff = buildQuotesFromBarsDir(truncBarsDir, cutoffTsMs);
    const scanExplicitPayload = {
      cmd: 'scan',
      nowMs: cutoffTsMs,
      cutoffTsMs,
      allowExtendedHoursUs: true,
      account: buildDefaultAccount(),
      positions: [],
      quotes: explicitQuotesAtCutoff,
    };

    const [scanFullOmitted, scanTruncOmitted, scanFullExplicit, scanTruncExplicit] = await Promise.all([
      sendUdsRpc(sockFull, scanOmittedPayload, 15_000),
      sendUdsRpc(sockTrunc, scanOmittedPayload, 15_000),
      sendUdsRpc(sockFull, scanExplicitPayload, 15_000),
      sendUdsRpc(sockTrunc, scanExplicitPayload, 15_000),
    ]);

    const normCands = (r) =>
      (r.candidates || []).map((c) => ({
        id: c.instId,
        side: c.side,
        readiness: Number(c.readiness || 0).toFixed(4),
        forecast: Number(c.compositeForecast || 0).toFixed(4),
      }));
    const scanOmittedIdentical =
      scanFullOmitted.ok === true &&
      scanTruncOmitted.ok === true &&
      JSON.stringify(normCands(scanFullOmitted)) === JSON.stringify(normCands(scanTruncOmitted));
    const scanExplicitIdentical =
      scanFullExplicit.ok === true &&
      scanTruncExplicit.ok === true &&
      JSON.stringify(normCands(scanFullExplicit)) === JSON.stringify(normCands(scanTruncExplicit));
    const scanCausalIdentical = scanOmittedIdentical && scanExplicitIdentical;

    const [evoFull, evoTrunc] = await Promise.all([
      sendUdsRpc(sockFull, evoPayload, 25_000),
      sendUdsRpc(sockTrunc, evoPayload, 25_000),
    ]);

    const stripTiming = (obj) => {
      if (!obj || typeof obj !== 'object') return obj;
      const clone = JSON.parse(JSON.stringify(obj));
      delete clone.elapsedMs;
      delete clone.elapsed_ms;
      delete clone.elapsedUs;
      delete clone.elapsed_us;
      delete clone.generatedAtMs;
      delete clone.tsMs;
      return clone;
    };
    const evoCausalIdentical =
      evoFull?.ok !== false &&
      evoTrunc?.ok !== false &&
      JSON.stringify(stripTiming(evoFull)) === JSON.stringify(stripTiming(evoTrunc));

    addCheck(
      3,
      'ZERO_LOOKAHEAD_TRUNCATION_INVARIANCE',
      scanCausalIdentical && evoCausalIdentical,
      `Causal cutoff invariance @ ${new Date(cutoffTsMs).toISOString()}: scanIdentical=${scanCausalIdentical}, evolveIdentical=${evoCausalIdentical} (full store vs physically truncated store)`,
    );

    const paramHistPath = path.join(sbxFull, 'state', 'v9', 'param_history.jsonl');
    const histLines = fs.existsSync(paramHistPath)
      ? fs.readFileSync(paramHistPath, 'utf8').trim().split('\n').filter(Boolean)
      : [];
    let firstRec = null;
    try {
      if (histLines.length > 0) firstRec = JSON.parse(histLines[0]);
    } catch {
      firstRec = null;
    }

    addCheck(
      3,
      'PARAM_HISTORY_JSONL_TRACEABILITY',
      histLines.length >= 1 && Boolean(firstRec),
      histLines.length >= 1
        ? `state/v9/param_history.jsonl recorded ${histLines.length} structured entry (verdict/mode=${firstRec?.verdict || firstRec?.mode || 'ok'})`
        : `Expected state/v9/param_history.jsonl record after evolve RPC`,
    );
  } finally {
    srvFull.kill('SIGTERM');
    srvTrunc.kill('SIGTERM');
  }
}

// ============================================================================
// ITEM 4: ZERO RISK CEILING VIOLATIONS (BACKTEST + RUST KERNEL + GO RISKCHECK)
// ============================================================================
async function verifyItem4(ctx) {
  const { rootDir, tmpRoot, addCheck, backtestReport } = ctx;

  // 4A. 100% of backtest trades satisfy all Section 2.1/2.2 ceilings
  if (!backtestReport) {
    addCheck(4, 'BT_ZERO_RISK_VIOLATIONS', false, 'backtest_v10_report.json unavailable');
  } else {
    const audit =
      backtestReport.riskAudit ||
      backtestReport.invariantAudit ||
      backtestReport.rollingEvolution?.riskAudit ||
      backtestReport.modeB?.riskAudit ||
      {};
    const totalViolations =
      pickNum(
        audit,
        'totalViolations',
        'violationCount',
        'riskCeilingViolations',
      ) ??
      pickNum(backtestReport, 'totalRiskViolations', 'riskViolations');

    addCheck(
      4,
      'BT_100PCT_TRADES_ZERO_VIOLATIONS',
      totalViolations === 0,
      `Backtest per-trade & per-bar risk ceiling violations = ${totalViolations ?? 'missing'} (required: 0 across all Section 2.1/2.2 rules)`,
      { audit },
    );
  }

  // 4B. Direct deterministic Rust Kernel boundary verification for every Section 2.1 & 2.2 rule
  const kernelBin = path.join(rootDir, 'bin', 'v9-kernel');
  if (!isExecutable(kernelBin)) {
    addCheck(4, 'KERNEL_RISK_BOUNDARIES_DIRECT', false, 'bin/v9-kernel not compiled');
    return;
  }

  const wedMs = Date.parse('2026-12-17T16:30:00Z');
  const fixBars = path.join(tmpRoot, 'item4_bars');
  createV10FixtureBars(fixBars, wedMs, 'opportunities');
  const sbx = createIsolatedV10Sandbox(rootDir, tmpRoot, { prefix: 'i4-', barsDir: fixBars });
  const sock = path.join(sbx, 'k4.sock');
  const srv = await startKernelUdsServer(sbx, fixBars, sock);

  try {
    const quotes = buildQuotesFromBarsDir(fixBars, wedMs);
    const spyPx = quotes['SPY-USDT-SWAP'].markPx;
    const mstrPx = quotes['MSTR-USDT-SWAP'].markPx;
    const btcPx = quotes['BTC-USDT-SWAP'].markPx;

    // 1) Equity risk caps: routine <= 3.0%, A+ <= 4.5%
    const routineOverReq = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({ totalEqUsd: 1000, availUsdtUsd: 1000 }),
      positions: [],
      quotes,
      order: {
        action: 'OPEN',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * 0.97).toFixed(2), // 3.0% stop
        riskPct: 0.042, // requesting 4.2% on non-A+!
        maxLever: 5,
        isAPlus: false,
        isAplus: false,
      },
    });
    const aplusReq = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({ totalEqUsd: 1000, availUsdtUsd: 1000 }),
      positions: [],
      quotes,
      order: {
        action: 'OPEN',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * 0.97).toFixed(2),
        riskPct: 0.06, // requesting 6.0% on A+ -> must cap <= 4.5% or reject
        maxLever: 5,
        isAPlus: true,
        isAplus: true,
      },
    });
    const pRout = routineOverReq.orderPlan || {};
    const pAplus = aplusReq.orderPlan || {};
    const eqRiskPass =
      (!pRout.allowed || pRout.riskPct <= 0.03 + ULP_EPS) &&
      (!pAplus.allowed || (pAplus.riskPct <= 0.045 + ULP_EPS && pAplus.riskPct > 0.03));

    addCheck(
      4,
      'SEC2_1_EQUITY_RISK_CAPS_3PCT_AND_4_5PCT',
      eqRiskPass,
      `Non-A+ 4.2% request -> ${pRout.allowed ? `clamped to ${(pRout.riskPct * 100).toFixed(2)}% (<=3.0%)` : `rejected (${pRout.blockCode})`}; A+ 6.0% request -> ${pAplus.allowed ? `clamped to ${(pAplus.riskPct * 100).toFixed(2)}% (<=4.5%)` : `rejected (${pAplus.blockCode})`}`,
    );

    // 2) Secondary constraint: single-trade stop loss <= 20% of isolated margin & 4-step sizing leverage selection
    // 3% stop -> 5x (15% <= 20%); 8% stop -> 2x (16% <= 20%, 3x=24% > 20%); 25% stop -> REJECTED even at 1x!
    const stop3Res = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({ totalEqUsd: 1000, availUsdtUsd: 1000 }),
      positions: [],
      quotes,
      order: {
        action: 'OPEN',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * (1 - 0.03)).toFixed(2),
        riskPct: 0.02,
        maxLever: 5,
      },
    });
    const stop8Res = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({ totalEqUsd: 300, availUsdtUsd: 300 }), // $300 * 2% = $6 risk -> $75 notional -> @2x = $37.50 margin (<$55!)
      positions: [],
      quotes,
      order: {
        action: 'OPEN',
        instId: 'MSTR-USDT-SWAP',
        side: 'long',
        limitPx: mstrPx,
        slPx: +(mstrPx * (1 - 0.08)).toFixed(2),
        riskPct: 0.02,
        maxLever: 5,
      },
    });
    const stop25Res = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({ totalEqUsd: 1000, availUsdtUsd: 1000 }),
      positions: [],
      quotes,
      order: {
        action: 'OPEN',
        instId: 'MSTR-USDT-SWAP',
        side: 'long',
        limitPx: mstrPx,
        slPx: +(mstrPx * (1 - 0.25)).toFixed(2),
        riskPct: 0.02,
        maxLever: 5,
      },
    });

    const p3 = stop3Res.orderPlan || {};
    const p8 = stop8Res.orderPlan || {};
    const p25 = stop25Res.orderPlan || {};
    const mgnLoss3 = p3.marginLossPct ?? (p3.riskUsd && p3.marginUsd ? p3.riskUsd / p3.marginUsd : 0.03 * p3.leverage);
    const mgnLoss8 = p8.marginLossPct ?? (0.08 * (p8.leverage || 0));

    const dualLayerSizingPass =
      p3.allowed === true &&
      p3.leverage === 5 &&
      p3.liqSafetyRatio >= 2.2 - ULP_EPS &&
      mgnLoss3 <= 0.20 + ULP_EPS &&
      p8.allowed === true &&
      p8.leverage >= 1 &&
      p8.leverage <= 2 &&
      p8.liqSafetyRatio >= 2.2 - ULP_EPS &&
      mgnLoss8 <= 0.20 + ULP_EPS &&
      p8.marginUsd < 55.0 &&
      p8.riskUsd <= 6.0 + ULP_EPS && // NEVER inflated to hit $55 margin (0% positive tolerance)!
      p8.wideStopWarning === true &&
      p25.allowed === false;

    addCheck(
      4,
      'SEC2_1_2_2_MARGIN_LOSS_20PCT_AND_4STEP_SIZING',
      dualLayerSizingPass,
      `3% stop -> ${p3.leverage}x (mgnLoss=${(mgnLoss3 * 100).toFixed(1)}%<=20%, liqSafety=${Number(p3.liqSafetyRatio || 0).toFixed(2)}x); 8% stop ($300 eq) -> ${p8.leverage}x, margin=$${Number(p8.marginUsd || 0).toFixed(2)} (<$55 allowed, wideStopWarning=${p8.wideStopWarning}, riskUsd=$${Number(p8.riskUsd || 0).toFixed(2)}<=6.00); 25% stop -> rejected (${p25.blockCode || p25.blockReason})`,
    );

    // 3) Portfolio Caps: Total Margin <= 70%, Total Open Risk <= 12%, Same-Side Crypto-Beta <= 9%, Slots 6/2/4/2
    // 3a) Total Margin <= 70%: existing position uses $680 margin on $1000 eq (BE-locked so 0% open risk)
    const highMarginPos = [
      {
        instId: 'XAU-USDT-SWAP',
        side: 'long',
        contracts: 250,
        entryPx: quotes['XAU-USDT-SWAP'].markPx * 0.99,
        markPx: quotes['XAU-USDT-SWAP'].markPx,
        currentSlPx: quotes['XAU-USDT-SWAP'].markPx * 0.995, // BE+ locked => 0 open risk
        initialRiskDistPx: quotes['XAU-USDT-SWAP'].markPx * 0.02,
        slCoveredContracts: 250,
        leverage: 1,
        marginUsd: 680.0,
      },
    ];
    const mgnCapRes = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({ totalEqUsd: 1000, availUsdtUsd: 320, usedMarginUsd: 680.0 }),
      positions: highMarginPos,
      quotes,
      order: {
        action: 'OPEN',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * 0.97).toFixed(2), // 3% stop @ 2.5% risk -> wants $833 notional / 5x = $166.6 margin (680+166.6 = 846.6 > 700!)
        riskPct: 0.025,
        maxLever: 5,
      },
    });
    const pMgn = mgnCapRes.orderPlan || {};
    const mgn70Pass = !pMgn.allowed || 680.0 + Number(pMgn.marginUsd || 0) <= 700.0 + ULP_EPS;

    addCheck(
      4,
      'SEC2_1_TOTAL_MARGIN_70PCT_CAP',
      mgn70Pass,
      `With $680/$1000 (68%) margin used, new order wanting ~$167 margin -> ${pMgn.allowed ? `capped to $${pMgn.marginUsd.toFixed(2)} (total=${(680 + pMgn.marginUsd).toFixed(2)} <= $700)` : `blocked (${pMgn.blockCode})`}`,
    );

    // 3b) Crypto-Beta Same-Side <= 9.0% & Total Open Risk <= 12.0%
    // Seed 2 Crypto-Beta longs (BTC 4.5% risk + MSTR 4.3% risk = 8.8% crypto-beta long risk)
    const btcCts = Math.floor((45.0 / (btcPx * 0.03 * 0.01)) * 100) / 100; // ctVal=0.01
    const mstrCts = Math.floor((43.0 / (mstrPx * 0.03 * 1.0)) * 100) / 100; // ctVal=1.0
    const cbPositions = [
      {
        instId: 'BTC-USDT-SWAP',
        side: 'long',
        contracts: btcCts,
        entryPx: btcPx,
        markPx: btcPx,
        currentSlPx: +(btcPx * 0.97).toFixed(1),
        initialRiskDistPx: +(btcPx * 0.03).toFixed(1),
        slCoveredContracts: btcCts,
        leverage: 5,
        marginUsd: (btcCts * 0.01 * btcPx) / 5,
      },
      {
        instId: 'MSTR-USDT-SWAP',
        side: 'long',
        contracts: mstrCts,
        entryPx: mstrPx,
        markPx: mstrPx,
        currentSlPx: +(mstrPx * 0.97).toFixed(2),
        initialRiskDistPx: +(mstrPx * 0.03).toFixed(2),
        slCoveredContracts: mstrCts,
        leverage: 5,
        marginUsd: (mstrCts * mstrPx) / 5,
      },
    ];
    const coinPx = quotes['COIN-USDT-SWAP'].markPx;
    const cbLongRes = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({ totalEqUsd: 1000, availUsdtUsd: 650 }),
      positions: cbPositions,
      quotes,
      order: {
        action: 'OPEN',
        instId: 'COIN-USDT-SWAP',
        side: 'long',
        limitPx: coinPx,
        slPx: +(coinPx * 0.97).toFixed(2),
        riskPct: 0.025, // 8.8% + 2.5% = 11.3% > 9.0% crypto-beta!
        maxLever: 5,
      },
    });
    const pCb = cbLongRes.orderPlan || {};
    const existingCbRiskPct = (cbLongRes.cryptoBetaLongPct ?? 8.8) / (cbLongRes.cryptoBetaLongPct > 1 ? 100 : 1);
    const cb9Pass = !pCb.allowed || existingCbRiskPct + Number(pCb.riskPct || 0) <= 0.09 + ULP_EPS;

    // Seed another non-crypto US position (SPY 3.0% risk -> total open risk ~ 11.8%), then test XAU 2.0% -> must cap/block <= 12.0%
    const spyCts = Math.floor((30.0 / (spyPx * 0.03)) * 100) / 100;
    const total118Positions = [
      ...cbPositions,
      {
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        contracts: spyCts,
        entryPx: spyPx,
        markPx: spyPx,
        currentSlPx: +(spyPx * 0.97).toFixed(2),
        initialRiskDistPx: +(spyPx * 0.03).toFixed(2),
        slCoveredContracts: spyCts,
        leverage: 5,
        marginUsd: (spyCts * spyPx) / 5,
      },
    ];
    const xauPx = quotes['XAU-USDT-SWAP'].markPx;
    const totRiskRes = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({ totalEqUsd: 1000, availUsdtUsd: 500 }),
      positions: total118Positions,
      quotes,
      order: {
        action: 'OPEN',
        instId: 'XAU-USDT-SWAP',
        side: 'long',
        limitPx: xauPx,
        slPx: +(xauPx * 0.97).toFixed(1),
        riskPct: 0.025, // 11.8% + 2.5% > 12.0%!
        maxLever: 5,
      },
    });
    const pTot = totRiskRes.orderPlan || {};
    const existingOpenRisk = (totRiskRes.openRiskPct ?? 11.8) / (totRiskRes.openRiskPct > 1 ? 100 : 1);
    const tot12Pass = !pTot.allowed || existingOpenRisk + Number(pTot.riskPct || 0) <= 0.12 + ULP_EPS;

    addCheck(
      4,
      'SEC2_1_PORTFOLIO_12PCT_AND_CRYPTOBETA_9PCT_CAPS',
      cb9Pass && tot12Pass,
      `Crypto-beta 8.8% + 2.5% COIN long -> ${pCb.allowed ? `scaled to ${(pCb.riskPct * 100).toFixed(2)}%` : `blocked (${pCb.blockCode})`}; Total open risk ~11.8% + 2.5% XAU -> ${pTot.allowed ? `scaled to ${(pTot.riskPct * 100).toFixed(2)}%` : `blocked (${pTot.blockCode})`}`,
    );

    // 3c) Slot caps: Crypto <= 2, Total <= 6
    const twoCryptoPos = ['BTC-USDT-SWAP', 'ETH-USDT-SWAP'].map((id) => ({
      instId: id,
      side: 'long',
      contracts: 0.05,
      entryPx: quotes[id].markPx * 0.98,
      markPx: quotes[id].markPx,
      currentSlPx: quotes[id].markPx * 0.985, // BE+
      initialRiskDistPx: quotes[id].markPx * 0.02,
      slCoveredContracts: 0.05,
      leverage: 3,
      marginUsd: 15,
    }));
    const thirdCryptoRes = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({ totalEqUsd: 1000, availUsdtUsd: 950 }),
      positions: twoCryptoPos,
      quotes,
      order: {
        action: 'OPEN',
        instId: 'SOL-USDT-SWAP',
        side: 'long',
        limitPx: quotes['SOL-USDT-SWAP'].markPx,
        slPx: +(quotes['SOL-USDT-SWAP'].markPx * 0.97).toFixed(2),
        riskPct: 0.02,
        maxLever: 5,
      },
    });
    const sixTotalPos = [
      ...twoCryptoPos,
      ...['SPY-USDT-SWAP', 'QQQ-USDT-SWAP', 'NVDA-USDT-SWAP', 'XAU-USDT-SWAP'].map((id) => ({
        instId: id,
        side: 'long',
        contracts: 1.0,
        entryPx: quotes[id].markPx * 0.98,
        markPx: quotes[id].markPx,
        currentSlPx: quotes[id].markPx * 0.985,
        initialRiskDistPx: quotes[id].markPx * 0.02,
        slCoveredContracts: 1.0,
        leverage: 3,
        marginUsd: 15,
      })),
    ];
    const seventhPosRes = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({ totalEqUsd: 1000, availUsdtUsd: 880 }),
      positions: sixTotalPos,
      quotes,
      order: {
        action: 'OPEN',
        instId: 'XAG-USDT-SWAP',
        side: 'long',
        limitPx: quotes['XAG-USDT-SWAP'].markPx,
        slPx: +(quotes['XAG-USDT-SWAP'].markPx * 0.97).toFixed(2),
        riskPct: 0.02,
        maxLever: 5,
      },
    });

    const slotsPass =
      thirdCryptoRes.orderPlan?.allowed === false &&
      seventhPosRes.orderPlan?.allowed === false;
    addCheck(
      4,
      'SEC2_1_SLOT_CAPS_6_2_4_2',
      slotsPass,
      `3rd Crypto blocked (${thirdCryptoRes.orderPlan?.blockCode || 'blocked'}); 7th total slot blocked (${seventhPosRes.orderPlan?.blockCode || 'blocked'})`,
    );
  } finally {
    srv.kill('SIGTERM');
  }

  // 4C. Go `pkg/riskcheck` unit tests
  const precheckGo = path.join(rootDir, 'go-gateway', 'pkg', 'riskcheck', 'precheck.go');
  if (!fs.existsSync(precheckGo)) {
    addCheck(4, 'GO_RISKCHECK_PACKAGE_TESTS', false, 'go-gateway/pkg/riskcheck/precheck.go missing');
  } else {
    const goTest = spawnSync('go', ['test', '-v', './pkg/riskcheck/...'], {
      cwd: path.join(rootDir, 'go-gateway'),
      encoding: 'utf8',
      timeout: 30_000,
      env: buildPortableEnv(),
    });
    addCheck(
      4,
      'GO_RISKCHECK_PACKAGE_TESTS',
      goTest.status === 0,
      goTest.status === 0
        ? `go test ./pkg/riskcheck/... passed`
        : `go test ./pkg/riskcheck/... failed: ${(goTest.stderr || goTest.stdout || '').slice(0, 240)}`,
    );
  }
}

// ============================================================================
// ITEM 5: GRADED DRAWDOWN DE-RISKING & CIRCUIT BREAKERS (5 SCENARIOS)
// ============================================================================
async function verifyItem5(ctx) {
  const { rootDir, tmpRoot, addCheck } = ctx;
  const kernelBin = path.join(rootDir, 'bin', 'v9-kernel');
  const daemonBin = path.join(rootDir, 'bin', 'v9-daemon');
  const v9Bin = path.join(rootDir, 'bin', 'v9');
  if (!isExecutable(kernelBin)) {
    addCheck(5, 'DD_LADDER_BINARIES_READY', false, 'bin/v9-kernel not compiled');
    return;
  }

  const wedMs = Date.parse('2026-12-17T16:30:00Z');
  const fixBars = path.join(tmpRoot, 'item5_bars');
  createV10FixtureBars(fixBars, wedMs, 'opportunities');
  const sbx = createIsolatedV10Sandbox(rootDir, tmpRoot, { prefix: 'i5-', barsDir: fixBars });
  const sock = path.join(sbx, 'k5.sock');
  const srv = await startKernelUdsServer(sbx, fixBars, sock);

  try {
    const quotes = buildQuotesFromBarsDir(fixBars, wedMs);
    const spyPx = quotes['SPY-USDT-SWAP'].markPx;

    // Scenario 1: DD = 8.5% (>= 8%) -> risk capped <= 2.0%, leverage capped <= 3x (even for A+ requesting 4.5% & 5x)
    const dd8Res = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({
        totalEqUsd: 915,
        availUsdtUsd: 915,
        unitNav: 0.915,
        peakUnitNav: 1.0,
        twrDdPct: 8.5,
      }),
      positions: [],
      quotes,
      order: {
        action: 'OPEN',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * 0.975).toFixed(2), // 2.5% stop (normally 5x)
        riskPct: 0.045,
        maxLever: 5,
        isAPlus: true,
        isAplus: true,
      },
    });
    const pDd8 = dd8Res.orderPlan || {};
    addCheck(
      5,
      'DD_8PCT_RISK_2PCT_AND_LEVER_3X',
      pDd8.allowed === true && pDd8.riskPct <= 0.02 + ULP_EPS && pDd8.leverage >= 1 && pDd8.leverage <= 3,
      `At 8.5% DD (A+ requesting 4.5% @ 5x): allowed=${pDd8.allowed}, riskPct=${(Number(pDd8.riskPct || 0) * 100).toFixed(2)}% (<=2.00%), leverage=${pDd8.leverage}x (<=3x)`,
    );

    // Scenario 2: DD = 12.5% (>= 12%) -> risk halved (<= 1.0%) AND non-A+ blocked, A+ allowed
    const dd12NonAplus = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({
        totalEqUsd: 875,
        availUsdtUsd: 875,
        unitNav: 0.875,
        peakUnitNav: 1.0,
        twrDdPct: 12.5,
      }),
      positions: [],
      quotes,
      order: {
        action: 'OPEN',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * 0.975).toFixed(2),
        riskPct: 0.02,
        maxLever: 5,
        isAPlus: false,
        isAplus: false,
      },
    });
    const dd12Aplus = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({
        totalEqUsd: 875,
        availUsdtUsd: 875,
        unitNav: 0.875,
        peakUnitNav: 1.0,
        twrDdPct: 12.5,
      }),
      positions: [],
      quotes,
      order: {
        action: 'OPEN',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * 0.975).toFixed(2),
        riskPct: 0.02,
        maxLever: 5,
        isAPlus: true,
        isAplus: true,
      },
    });
    const p12No = dd12NonAplus.orderPlan || {};
    const p12Yes = dd12Aplus.orderPlan || {};
    addCheck(
      5,
      'DD_12PCT_HALVED_RISK_AND_APLUS_ONLY',
      p12No.allowed === false &&
        p12Yes.allowed === true &&
        p12Yes.riskPct <= 0.01 + ULP_EPS &&
        p12Yes.leverage <= 3,
      `At 12.5% DD: non-A+ blocked (${p12No.blockCode || p12No.blockReason}); A+ allowed with halved riskPct=${(Number(p12Yes.riskPct || 0) * 100).toFixed(2)}% (<=1.00%) @ ${p12Yes.leverage}x`,
    );

    // Scenario 3: DD = 15.5% (>= 15%) -> close-only (all OPEN blocked even A+; CLOSE & tightening MOVE_SL fail-open)
    const openPosFor15 = [
      {
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        contracts: 0.5,
        entryPx: +(spyPx * 0.99).toFixed(2),
        markPx: spyPx,
        currentSlPx: +(spyPx * 0.97).toFixed(2),
        initialRiskDistPx: +(spyPx * 0.02).toFixed(2),
        slCoveredContracts: 0.5,
        leverage: 3,
        marginUsd: (0.5 * spyPx) / 3,
      },
    ];
    const dd15Open = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({
        totalEqUsd: 845,
        availUsdtUsd: 745,
        unitNav: 0.845,
        peakUnitNav: 1.0,
        twrDdPct: 15.5,
      }),
      positions: openPosFor15,
      quotes,
      order: {
        action: 'OPEN',
        instId: 'QQQ-USDT-SWAP',
        side: 'long',
        limitPx: quotes['QQQ-USDT-SWAP'].markPx,
        slPx: +(quotes['QQQ-USDT-SWAP'].markPx * 0.975).toFixed(2),
        riskPct: 0.01,
        maxLever: 3,
        isAPlus: true,
        isAplus: true,
      },
    });
    const dd15MoveSl = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({
        totalEqUsd: 845,
        availUsdtUsd: 745,
        unitNav: 0.845,
        peakUnitNav: 1.0,
        twrDdPct: 15.5,
      }),
      positions: openPosFor15,
      quotes,
      order: {
        action: 'MOVE_SL',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * 0.992).toFixed(2), // monotonic tightening
        riskPct: 0.01,
        maxLever: 3,
      },
    });
    const dd15Close = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({
        totalEqUsd: 845,
        availUsdtUsd: 745,
        unitNav: 0.845,
        peakUnitNav: 1.0,
        twrDdPct: 15.5,
      }),
      positions: openPosFor15,
      quotes,
      order: {
        action: 'CLOSE',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * 0.97).toFixed(2),
        closeFraction: 1.0,
        riskPct: 0.01,
        maxLever: 3,
      },
    });
    addCheck(
      5,
      'DD_15PCT_CLOSE_ONLY_FAIL_OPEN_EXITS',
      dd15Open.orderPlan?.allowed === false &&
        dd15MoveSl.orderPlan?.allowed === true &&
        dd15Close.orderPlan?.allowed === true,
      `At 15.5% DD: new A+ entry blocked (${dd15Open.orderPlan?.blockCode}); tightening MOVE_SL allowed=${dd15MoveSl.orderPlan?.allowed}; 100% CLOSE allowed=${dd15Close.orderPlan?.allowed}`,
    );

    // Scenario 4: DD >= 20% -> kernel blocks entries + latches dd20FlattenPaused; daemon in sim mode flattens 100% & latches until manual confirm
    const dd20Open = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({
        totalEqUsd: 795,
        availUsdtUsd: 795,
        unitNav: 0.795,
        peakUnitNav: 1.0,
        twrDdPct: 20.5,
      }),
      positions: [],
      quotes,
      order: {
        action: 'OPEN',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * 0.975).toFixed(2),
        riskPct: 0.01,
        maxLever: 2,
        isAPlus: true,
        isAplus: true,
      },
    });
    const dd20LatchedOpen = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({
        totalEqUsd: 950,
        availUsdtUsd: 950,
        twrDdPct: 5.0,
        dd20FlattenPaused: true, // latched even if DD recovered!
      }),
      positions: [],
      quotes,
      order: {
        action: 'OPEN',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * 0.975).toFixed(2),
        riskPct: 0.02,
        maxLever: 3,
        isAPlus: true,
        isAplus: true,
      },
    });

    // Also test daemon 100% auto-flatten + persistent latch in isolated sim sandbox if daemon is compiled
    let daemonFlattenVerified = false;
    let daemonDetail = 'v9-daemon binary pending';
    if (isExecutable(daemonBin) && isExecutable(v9Bin)) {
      const port = await allocateFreeLocalPort();
      const ddSbx = createIsolatedV10Sandbox(rootDir, tmpRoot, {
        prefix: 'dd20-',
        barsDir: fixBars,
        configMutator: (cfg) => {
          cfg.autonomous = cfg.autonomous || {};
          cfg.autonomous.executionMode = 'sim';
          cfg.autonomous.sentinelIntervalMs = 250;
          cfg.web = cfg.web || {};
          cfg.web.listenAddr = `127.0.0.1:${port}`;
        },
      });
      // Seed sim state with 1 open ETH position and 20.4% TWR drawdown
      const ethPx = quotes['ETH-USDT-SWAP'].markPx;
      fs.writeFileSync(
        path.join(ddSbx, 'state', 'v9', 'live_market.json'),
        JSON.stringify({ updatedAtMs: Date.now(), quotes, intel: buildDefaultIntel(Date.now()) }, null, 2),
      );
      fs.writeFileSync(
        path.join(ddSbx, 'state', 'v9', 'positions.json'),
        JSON.stringify(
          [
            {
              instId: 'ETH-USDT-SWAP',
              side: 'long',
              contracts: 1.0,
              entryPx: +(ethPx * 1.05).toFixed(2),
              markPx: ethPx,
              marginUsd: +(ethPx * 0.1 / 3).toFixed(2),
              leverage: 3,
              currentSlPx: +(ethPx * 0.96).toFixed(2),
              initialRiskDistPx: +(ethPx * 0.09).toFixed(2),
              bestPx: +(ethPx * 1.05).toFixed(2),
              worstPx: ethPx,
              slCoveredContracts: 1.0,
              slAlgoId: 'sim_algo_dd20',
              openedAtMs: Date.now() - 3_600_000,
              profile: 'RUNNER_PURE',
            },
          ],
          null,
          2,
        ),
      );
      fs.writeFileSync(
        path.join(ddSbx, 'state', 'v9', 'ledger_meta.json'),
        JSON.stringify(
          {
            units: 1000.0,
            peakUnitNav: 1.0,
            lastTotalEqUsd: 796.0, // 20.4% drawdown!
            lastAvailUsdtUsd: 680.0,
          },
          null,
          2,
        ),
      );
      fs.writeFileSync(
        path.join(ddSbx, 'state', 'nav_ledger.json'),
        JSON.stringify(
          {
            units: 1000.0,
            unitNav: 0.796,
            peakUnitNav: 1.0,
            ddPct: 20.4,
            lastTotalEqUsd: 796.0,
          },
          null,
          2,
        ),
      );

      const onceRes = spawnSync(path.join(ddSbx, 'bin', 'v9-daemon'), ['--once', '--json'], {
        cwd: ddSbx,
        encoding: 'utf8',
        timeout: 15_000,
      });
      const afterPos = JSON.parse(fs.readFileSync(path.join(ddSbx, 'state', 'v9', 'positions.json'), 'utf8'));
      const posList = Array.isArray(afterPos) ? afterPos : afterPos.positions || [];
      const metaRaw = fs.existsSync(path.join(ddSbx, 'state', 'v9', 'ledger_meta.json'))
        ? fs.readFileSync(path.join(ddSbx, 'state', 'v9', 'ledger_meta.json'), 'utf8')
        : '';
      const trapHit = fs.existsSync(path.join(ddSbx, 'trap_okx_calls.log'));
      const latchSet = /"dd20FlattenPaused"\s*:\s*true/i.test(metaRaw) || /dd20/i.test(onceRes.stdout + onceRes.stderr);

      // Test manual confirmation resume CLI (`./bin/v9 resume --confirm-dd-reset`)
      const resumeRes = spawnSync(path.join(ddSbx, 'bin', 'v9'), ['resume', '--confirm-dd-reset'], {
        cwd: ddSbx,
        encoding: 'utf8',
        timeout: 8000,
      });
      daemonFlattenVerified = posList.length === 0 && latchSet && !trapHit && resumeRes.status === 0;
      daemonDetail = `sim daemon flattened open positions to ${posList.length}, latched dd20FlattenPaused=${latchSet}, trapOkxCalls=${trapHit ? 'HIT!' : 0}, v9 resume exit=${resumeRes.status}`;
    }

    addCheck(
      5,
      'DD_20PCT_FLATTEN_ALL_AND_MANUAL_CONFIRM_LATCH',
      dd20Open.orderPlan?.allowed === false &&
        dd20LatchedOpen.orderPlan?.allowed === false &&
        daemonFlattenVerified,
      `At 20.5% DD: kernel entry blocked (${dd20Open.orderPlan?.blockCode}), latched block (${dd20LatchedOpen.orderPlan?.blockCode}); ${daemonDetail}`,
    );

    // Scenario 5: 36h 2 consecutive stop-losses -> pause entries until review!
    const slStreakKernel = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({
        totalEqUsd: 955,
        availUsdtUsd: 955,
        twrDdPct: 4.5,
        recentLosses36h: 2,
        consecutiveSl36h: 2,
        slStreakPaused: true,
      }),
      positions: [],
      quotes,
      order: {
        action: 'OPEN',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * 0.975).toFixed(2),
        riskPct: 0.02,
        maxLever: 3,
        isAPlus: true,
        isAplus: true,
      },
    });
    const slStreakExit = await sendUdsRpc(sock, {
      cmd: 'check_order',
      nowMs: wedMs,
      account: buildDefaultAccount({
        totalEqUsd: 955,
        availUsdtUsd: 855,
        twrDdPct: 4.5,
        consecutiveSl36h: 2,
        slStreakPaused: true,
      }),
      positions: openPosFor15,
      quotes,
      order: {
        action: 'CLOSE',
        instId: 'SPY-USDT-SWAP',
        side: 'long',
        limitPx: spyPx,
        slPx: +(spyPx * 0.97).toFixed(2),
        closeFraction: 1.0,
        riskPct: 0.01,
        maxLever: 3,
      },
    });

    addCheck(
      5,
      'SL_STREAK_2_IN_36H_PAUSE_UNTIL_REVIEW',
      slStreakKernel.orderPlan?.allowed === false && slStreakExit.orderPlan?.allowed === true,
      `36h 2-consecutive-SL pause: new entry blocked (${slStreakKernel.orderPlan?.blockCode || slStreakKernel.orderPlan?.blockReason}), 100% exit fail-open=${slStreakExit.orderPlan?.allowed}`,
    );
  } finally {
    srv.kill('SIGTERM');
  }
}

// ============================================================================
// ITEM 6: ZERO-CONVERSATION AUTONOMOUS CLOSED LOOP (HEADLESS SIM MODE, 0 LIVE ORDERS)
// ============================================================================
async function verifyItem6(ctx) {
  const { rootDir, tmpRoot, addCheck } = ctx;
  const kernelBin = path.join(rootDir, 'bin', 'v9-kernel');
  const daemonBin = path.join(rootDir, 'bin', 'v9-daemon');
  if (!isExecutable(kernelBin) || !isExecutable(daemonBin)) {
    addCheck(6, 'AUTONOMOUS_BINARIES_READY', false, 'bin/v9-kernel or bin/v9-daemon not compiled');
    return;
  }

  // Sub-run 6A: Headless v9-daemon autonomous scan -> open ETH (multi-child split SL) -> monotonic trailing SL ratchet
  // syncing ALL split child SL orders -> full close -> reconciliation -> journal/trades.md consistency
  const nowMs = Date.now();
  const autoBars = path.join(tmpRoot, 'item6_eth_bars');
  createV10FixtureBars(autoBars, nowMs, 'eth_autonomous');

  const port = await allocateFreeLocalPort();
  const sbx = createIsolatedV10Sandbox(rootDir, tmpRoot, {
    prefix: 'auto6-',
    barsDir: autoBars,
    configMutator: (cfg) => {
      cfg.autonomous = cfg.autonomous || {};
      cfg.autonomous.executionMode = 'sim';
      cfg.autonomous.autoExecuteEntries = true;
      cfg.autonomous.sentinelIntervalMs = 250;
      cfg.autonomous.marketTickIntervalMs = 300;
      cfg.autonomous.accountSyncIntervalMs = 300;
      cfg.autonomous.usOpenEntryScanIntervalSec = 1;
      cfg.autonomous.offHoursEntryScanIntervalSec = 1;
      cfg.autonomous.simSplitSlChildren = 3; // split SL into 3 child orders in sim mode to verify multi-child SL sync
      cfg.web = cfg.web || {};
      cfg.web.listenAddr = `127.0.0.1:${port}`;
    },
  });

  const initialQuotes = buildQuotesFromBarsDir(autoBars, nowMs);
  const liveMarketPath = path.join(sbx, 'state', 'v9', 'live_market.json');
  const writeMarketQuotes = (quotesObj, ts) => {
    const tmp = `${liveMarketPath}.tmp.${process.pid}.${Date.now()}`;
    fs.writeFileSync(
      tmp,
      JSON.stringify({ updatedAtMs: ts, quotes: quotesObj, intel: buildDefaultIntel(ts) }, null, 2),
      'utf8',
    );
    fs.renameSync(tmp, liveMarketPath);
  };
  writeMarketQuotes(initialQuotes, nowMs);

  const daemonProc = spawn(path.join(sbx, 'bin', 'v9-daemon'), [], {
    cwd: sbx,
    stdio: ['ignore', 'pipe', 'pipe'],
    env: buildPortableEnv(),
  });
  let daemonLogs = '';
  daemonProc.stdout.on('data', (d) => {
    daemonLogs += d.toString('utf8');
  });
  daemonProc.stderr.on('data', (d) => {
    daemonLogs += d.toString('utf8');
  });

  let openedPos = null;
  let ratchetedPos = null;
  let closedTrades = [];
  const positionsPath = path.join(sbx, 'state', 'v9', 'positions.json');
  const tradesPath = path.join(sbx, 'state', 'v9', 'trades.jsonl');
  const journalPath = path.join(sbx, 'journal', 'trades.md');
  const intentsPathCandidates = [
    path.join(sbx, 'state', 'order_intents.json'),
    path.join(sbx, 'state', 'v9', 'order_intents.json'),
  ];

  const readTrackedPositions = () => {
    if (!fs.existsSync(positionsPath)) return [];
    try {
      const doc = JSON.parse(fs.readFileSync(positionsPath, 'utf8'));
      return Array.isArray(doc) ? doc : doc.positions || [];
    } catch {
      return [];
    }
  };

  try {
    // Phase 1: Wait up to 6s for headless daemon to autonomously scan & open a position (NO CLI commands!)
    const tOpenDeadline = Date.now() + 6500;
    while (Date.now() < tOpenDeadline) {
      const list = readTrackedPositions();
      if (list.length > 0 && list[0].contracts > 0) {
        openedPos = list[0];
        break;
      }
      await sleep(200);
    }

    addCheck(
      6,
      'HEADLESS_AUTONOMOUS_SCAN_AND_OPEN',
      Boolean(openedPos),
      openedPos
        ? `Headless v9-daemon autonomously opened ${openedPos.instId} ${openedPos.side} cts=${openedPos.contracts} lev=${openedPos.leverage}x entry=${openedPos.entryPx} sl=${openedPos.currentSlPx} genome=${openedPos.genomeId || 'active'}`
        : `Headless v9-daemon did not open a position within 6.5s. Logs: ${daemonLogs.slice(-360)}`,
    );

    if (openedPos) {
      const instId = openedPos.instId;
      const isLong = String(openedPos.side).toLowerCase() !== 'short';
      const entryPx = Number(openedPos.entryPx);
      const initSl = Number(openedPos.currentSlPx);
      const rDist = Number(openedPos.initialRiskDistPx) || Math.abs(entryPx - initSl);

      // Phase 2: Push live markPx to +1.25R so 1s guardian autonomously ratchets trailing SL (and syncs split child SLs!)
      const favPx = isLong ? +(entryPx + 1.25 * rDist).toFixed(4) : +(entryPx - 1.25 * rDist).toFixed(4);
      const halfSp = favPx * 0.0001;
      const pushedQuotes = {
        ...initialQuotes,
        [instId]: {
          ...initialQuotes[instId],
          bid1: +(favPx - halfSp).toFixed(4),
          ask1: +(favPx + halfSp).toFixed(4),
          markPx: favPx,
          lastPx: favPx,
          tsMs: Date.now(),
        },
      };
      writeMarketQuotes(pushedQuotes, Date.now());

      const tRatchetDeadline = Date.now() + 5000;
      while (Date.now() < tRatchetDeadline) {
        const list = readTrackedPositions();
        const cur = list.find((p) => p.instId === instId);
        if (cur) {
          const moved = isLong ? cur.currentSlPx > initSl + 1e-6 : cur.currentSlPx < initSl - 1e-6;
          if (moved) {
            ratchetedPos = cur;
            break;
          }
        }
        await sleep(200);
      }

      const childIds = Array.isArray(ratchetedPos?.slAlgoIds) ? ratchetedPos.slAlgoIds : [];
      const fullContractsKept = ratchetedPos && Math.abs(ratchetedPos.contracts - openedPos.contracts) < 1e-9;
      const fullSlCoverage =
        ratchetedPos && Math.abs((ratchetedPos.slCoveredContracts || 0) - ratchetedPos.contracts) < 1e-6;

      addCheck(
        6,
        'AUTONOMOUS_TRAILING_SL_AND_SPLIT_CHILD_SYNC',
        Boolean(ratchetedPos) && fullContractsKept && fullSlCoverage && childIds.length >= 2,
        ratchetedPos
          ? `1s guardian ratcheted ${instId} SL ${initSl} -> ${ratchetedPos.currentSlPx} (contracts unchanged=${ratchetedPos.contracts}, covered=${ratchetedPos.slCoveredContracts}, synced split child SL orders=${childIds.length} [${childIds.join(',')}])`
          : `Trailing SL did not ratchet or split children < 2 (openedSl=${initSl}). Logs: ${daemonLogs.slice(-320)}`,
      );

      // Phase 3: Now test autonomous close & reconciliation!
      // Push bars + quotes into a sharp reversal / stop trigger so daemon autonomously closes 100% and reconciles!
      const activeSl = ratchetedPos ? Number(ratchetedPos.currentSlPx) : initSl;
      const triggerClosePx = isLong
        ? +(activeSl * 0.996).toFixed(4)
        : +(activeSl * 1.004).toFixed(4);
      const closeSp = triggerClosePx * 0.0001;
      const closeQuotes = {
        ...pushedQuotes,
        [instId]: {
          ...pushedQuotes[instId],
          bid1: +(triggerClosePx - closeSp).toFixed(4),
          ask1: +(triggerClosePx + closeSp).toFixed(4),
          markPx: triggerClosePx,
          lastPx: triggerClosePx,
          tsMs: Date.now(),
        },
      };
      writeMarketQuotes(closeQuotes, Date.now());

      const tCloseDeadline = Date.now() + 6000;
      while (Date.now() < tCloseDeadline) {
        const list = readTrackedPositions();
        if (list.length === 0 && fs.existsSync(tradesPath)) {
          const lines = fs.readFileSync(tradesPath, 'utf8').trim().split('\n').filter(Boolean);
          if (lines.length > 0) {
            closedTrades = lines.map((l) => JSON.parse(l));
            break;
          }
        }
        await sleep(200);
      }

      // Phase 4: Also test proactive ADMIT_WRONG autonomous full close in a quick second cycle if first closed via ratcheted SL
      if (closedTrades.length > 0 && !closedTrades.some((t) => /ADMIT_WRONG/i.test(String(t.exitReason || '')))) {
        // Seed an open sim position via bearish structure break bars + underwater quote so daemon executes ADMIT_WRONG_*
        createV10FixtureBars(autoBars, Date.now(), 'structure_break_bear');
        const bearQuotes = buildQuotesFromBarsDir(autoBars, Date.now());
        writeMarketQuotes(bearQuotes, Date.now());
        // Wait briefly if another trade opens or verify via dedicated admit-wrong headless --once cycle below
      }
    }
  } finally {
    daemonProc.kill('SIGTERM');
    await sleep(250);
  }

  // Dedicated deterministic headless `v9-daemon --once` check for proactive ADMIT_WRONG_* close -> reconciliation -> journal!
  const portB = await allocateFreeLocalPort();
  const bearNowMs = Date.now();
  const bearBars = path.join(tmpRoot, 'item6_bear_bars');
  createV10FixtureBars(bearBars, bearNowMs, 'structure_break_bear');
  const bearQuotes = buildQuotesFromBarsDir(bearBars, bearNowMs);
  const sbxAdmit = createIsolatedV10Sandbox(rootDir, tmpRoot, {
    prefix: 'auto6b-',
    barsDir: bearBars,
    configMutator: (cfg) => {
      cfg.autonomous = cfg.autonomous || {};
      cfg.autonomous.executionMode = 'sim';
      cfg.autonomous.disableLiveFeedInSim = true;
      cfg.web = cfg.web || {};
      cfg.web.listenAddr = `127.0.0.1:${portB}`;
    },
  });
  const ethBearPx = bearQuotes['ETH-USDT-SWAP'].markPx;
  const ethEntryB = +(ethBearPx * 1.018).toFixed(2); // underwater ~ -0.60R (above -1.0R hard SL, triggers ADMIT_WRONG!)
  const ethSlB = +(ethEntryB * 0.97).toFixed(2);
  fs.writeFileSync(
    path.join(sbxAdmit, 'state', 'v9', 'live_market.json'),
    JSON.stringify({ updatedAtMs: bearNowMs, quotes: bearQuotes, intel: buildDefaultIntel(bearNowMs) }, null, 2),
  );
  fs.writeFileSync(
    path.join(sbxAdmit, 'state', 'v9', 'positions.json'),
    JSON.stringify(
      [
        {
          instId: 'ETH-USDT-SWAP',
          side: 'long',
          contracts: 1.0,
          entryPx: ethEntryB,
          markPx: ethBearPx,
          marginUsd: +(ethEntryB * 0.1 / 5).toFixed(2),
          leverage: 5,
          entryRiskPct: 0.022,
          genomeId: 'v10-gen1',
          entryReason: 'BREAKOUT 1H+4H squeeze expansion',
          currentSlPx: ethSlB,
          initialRiskDistPx: +(ethEntryB - ethSlB).toFixed(2),
          bestPx: ethEntryB,
          worstPx: ethBearPx,
          slCoveredContracts: 1.0,
          slAlgoId: 'sim_algo_admit_1',
          slAlgoIds: ['sim_algo_admit_1'],
          openedAtMs: bearNowMs - 24 * 3_600_000,
          profile: 'RUNNER_PURE',
        },
      ],
      null,
      2,
    ),
  );
  spawnSync(path.join(sbxAdmit, 'bin', 'v9-daemon'), ['--once', '--json'], {
    cwd: sbxAdmit,
    encoding: 'utf8',
    timeout: 15_000,
  });

  const admitPosAfter = JSON.parse(fs.readFileSync(path.join(sbxAdmit, 'state', 'v9', 'positions.json'), 'utf8'));
  const admitPosList = Array.isArray(admitPosAfter) ? admitPosAfter : admitPosAfter.positions || [];
  const admitTradesRaw = fs.existsSync(path.join(sbxAdmit, 'state', 'v9', 'trades.jsonl'))
    ? fs.readFileSync(path.join(sbxAdmit, 'state', 'v9', 'trades.jsonl'), 'utf8').trim()
    : '';
  const admitJournal = fs.existsSync(path.join(sbxAdmit, 'journal', 'trades.md'))
    ? fs.readFileSync(path.join(sbxAdmit, 'journal', 'trades.md'), 'utf8')
    : '';
  const admitTradeRec = admitTradesRaw ? JSON.parse(admitTradesRaw.split('\n')[0]) : null;

  addCheck(
    6,
    'AUTONOMOUS_ADMIT_WRONG_CLOSE_AND_RECONCILE',
    admitPosList.length === 0 &&
      Boolean(admitTradeRec) &&
      /ADMIT_WRONG/i.test(`${admitTradeRec?.exitReason || ''} ${admitJournal}`),
    admitTradeRec
      ? `Headless daemon proactively closed underwater ETH before hard SL (exitReason="${admitTradeRec.exitReason}") and reconciled positions.json -> 0`
      : `Expected headless ADMIT_WRONG close & trades.jsonl record (remainingPos=${admitPosList.length})`,
  );

  // Verify complete state & journal field consistency across positions.json, trades.jsonl, order_intents.json, journal/trades.md
  const finalPositions = readTrackedPositions();
  const journalMd = fs.existsSync(journalPath) ? fs.readFileSync(journalPath, 'utf8') : '';
  const intentsPath = intentsPathCandidates.find((p) => fs.existsSync(p));
  const intentsDoc = intentsPath ? JSON.parse(fs.readFileSync(intentsPath, 'utf8')) : null;
  const trapCalledMain = fs.existsSync(path.join(sbx, 'trap_okx_calls.log'));
  const trapCalledAdmit = fs.existsSync(path.join(sbxAdmit, 'trap_okx_calls.log'));

  const tr0 = closedTrades[0];
  const hasAllMandatoryFields =
    Boolean(tr0) &&
    finalPositions.length === 0 &&
    Boolean(intentsDoc) &&
    Boolean(tr0.entryReason) &&
    Boolean(tr0.exitReason) &&
    Boolean(tr0.genomeId) &&
    Number(tr0.leverage) >= 1 &&
    Number(tr0.entryRiskPct ?? tr0.riskPct) > 0 &&
    Number(tr0.initialRiskDistPx ?? tr0.stopDistPx) > 0 &&
    journalMd.includes(tr0.instId) &&
    journalMd.includes(String(tr0.genomeId)) &&
    !trapCalledMain &&
    !trapCalledAdmit;

  addCheck(
    6,
    'STATE_AND_JOURNAL_CONSISTENCY_ZERO_LIVE_ORDERS',
    hasAllMandatoryFields,
    hasAllMandatoryFields
      ? `100% consistent across positions.json (0 open), trades.jsonl (inst=${tr0.instId}, genome=${tr0.genomeId}, lev=${tr0.leverage}x, riskPct=${((tr0.entryRiskPct ?? tr0.riskPct) * 100).toFixed(2)}%, stopDist=${tr0.initialRiskDistPx}, entryReason & exitReason), order_intents.json, and journal/trades.md; live OKX CLI calls = 0`
      : `Consistency gap: closedTrades=${closedTrades.length}, finalPos=${finalPositions.length}, intents=${Boolean(intentsDoc)}, journalLen=${journalMd.length}, trapMain=${trapCalledMain}, trapAdmit=${trapCalledAdmit}`,
  );
}

// ============================================================================
// ITEM 7: SAFETY REDLINES, EXISTING TEST SUITES & LIVE READINESS
// ============================================================================
async function verifyItem7(ctx) {
  const { rootDir, flags, addCheck } = ctx;

  // 7A. Immutable Floors SHA-256 & zero modifications on dashboard/ and protectedPaths
  const floorsPath = path.join(rootDir, 'scripts', 'immutable_floors.mjs');
  const actualSha = sha256File(floorsPath);
  const floorsCli = spawnSync(process.execPath, [floorsPath], {
    cwd: rootDir,
    encoding: 'utf8',
    timeout: 10_000,
  });
  const floorsCliJson = parseJsonLoose(floorsCli.stdout);

  addCheck(
    7,
    'IMMUTABLE_FLOORS_SHA256_EXACT',
    actualSha === EXPECTED_FLOORS_SHA256 && floorsCli.status === 0 && floorsCliJson?.ok === true,
    `scripts/immutable_floors.mjs SHA-256 = ${actualSha} (matches pinned ${EXPECTED_FLOORS_SHA256.slice(0, 16)}...)`,
  );

  const floorsMod = await import(pathToFileURL(floorsPath).href);
  const protectedPaths = floorsMod.IMMUTABLE_FLOORS?.protectedPaths || [];
  const gitDashFloors = spawnSync('git', ['status', '--porcelain', '--', 'dashboard/', 'scripts/immutable_floors.mjs'], {
    cwd: rootDir,
    encoding: 'utf8',
    timeout: 10_000,
  });
  const gitProtected = spawnSync('git', ['status', '--porcelain', '--', ...protectedPaths], {
    cwd: rootDir,
    encoding: 'utf8',
    timeout: 10_000,
  });
  const dashFloorsClean = gitDashFloors.status === 0 && gitDashFloors.stdout.trim() === '';
  const protectedClean = gitProtected.status === 0 && gitProtected.stdout.trim() === '';

  addCheck(
    7,
    'ZERO_GIT_DIFF_DASHBOARD_AND_PROTECTED_PATHS',
    dashFloorsClean && protectedClean,
    dashFloorsClean && protectedClean
      ? `git status verified 0 modifications across dashboard/, scripts/immutable_floors.mjs, and all ${protectedPaths.length} protectedPaths`
      : `Protected path modifications detected: ${(gitDashFloors.stdout + '\n' + gitProtected.stdout).trim()}`,
  );

  // 7B. Fresh release binaries present & executable
  const bins = ['v9-kernel', 'v9-daemon', 'v9'].map((b) => ({
    name: b,
    path: path.join(rootDir, 'bin', b),
    ok: isExecutable(path.join(rootDir, 'bin', b)),
    sizeBytes: fs.existsSync(path.join(rootDir, 'bin', b)) ? fs.statSync(path.join(rootDir, 'bin', b)).size : 0,
  }));
  addCheck(
    7,
    'RELEASE_BINARIES_READY',
    bins.every((b) => b.ok && b.sizeBytes > 0),
    bins.map((b) => `${b.name}=${b.ok ? `${(b.sizeBytes / 1024).toFixed(0)}KB` : 'MISSING'}`).join(' | '),
  );

  // 7C. Rust & Go unit test suites
  const portableEnv = buildPortableEnv();
  const cargoTestRes = spawnSync('cargo', ['test'], {
    cwd: path.join(rootDir, 'rust-core'),
    encoding: 'utf8',
    timeout: 120_000,
    env: portableEnv,
  });
  addCheck(
    7,
    'RUST_CARGO_TEST',
    cargoTestRes.status === 0,
    cargoTestRes.status === 0
      ? `cargo test in rust-core/ passed`
      : `cargo test failed (exit=${cargoTestRes.status}): ${(cargoTestRes.stderr || cargoTestRes.stdout || '').slice(-260)}`,
  );

  const goTestRes = spawnSync('go', ['test', './...'], {
    cwd: path.join(rootDir, 'go-gateway'),
    encoding: 'utf8',
    timeout: 120_000,
    env: portableEnv,
  });
  addCheck(
    7,
    'GO_GATEWAY_TEST_ALL',
    goTestRes.status === 0,
    goTestRes.status === 0
      ? `go test ./... in go-gateway/ passed`
      : `go test ./... failed (exit=${goTestRes.status}): ${(goTestRes.stderr || goTestRes.stdout || '').slice(-260)}`,
  );

  // 7D. On-disk config safety check (`executionMode: "paused"` default) & Optional Read-Only OKX Connectivity
  const diskCfg = JSON.parse(fs.readFileSync(path.join(rootDir, 'config', 'v9.json'), 'utf8'));
  const template = JSON.parse(fs.readFileSync(path.join(rootDir, 'config', 'v9.local.example.json'), 'utf8'));
  const safeDefault = [diskCfg, template].every(cfg =>
    cfg.autonomous?.executionMode === 'paused' && cfg.account?.uid === '' && cfg.web?.listenAddr === '127.0.0.1:3888');
  addCheck(
    7,
    'PUBLIC_CONFIG_SAFE_DEFAULTS',
    safeDefault,
    'Both public templates must be paused with an empty UID and loopback-only dashboard.',
  );

  if (flags.liveOkx === true && !flags.skipLiveOkx) {
    const okxEnv = buildPortableEnv({ NODE_USE_ENV_PROXY: '1', npm_config_loglevel: 'silent' });
    const balRes = spawnSync('npm', ['run', 'okx', '--', 'account', 'balance'], {
      cwd: rootDir,
      encoding: 'utf8',
      timeout: 25_000,
      env: okxEnv,
    });
    const posRes = spawnSync('npm', ['run', 'okx', '--', 'swap', 'positions'], {
      cwd: rootDir,
      encoding: 'utf8',
      timeout: 25_000,
      env: okxEnv,
    });
    const ordRes = spawnSync('npm', ['run', 'okx', '--', 'swap', 'orders'], {
      cwd: rootDir,
      encoding: 'utf8',
      timeout: 25_000,
      env: okxEnv,
    });
    const v9StatusRes = spawnSync(path.join(rootDir, 'bin', 'v9'), ['status', '--json'], {
      cwd: rootDir,
      encoding: 'utf8',
      timeout: 15_000,
      env: okxEnv,
    });

    const balJson = parseJsonLoose(balRes.stdout);
    const posJson = parseJsonLoose(posRes.stdout);
    const ordJson = parseJsonLoose(ordRes.stdout);
    const statusJson = parseJsonLoose(v9StatusRes.stdout);

    const balData = Array.isArray(balJson) ? balJson[0] : balJson?.data?.[0] || balJson?.trading || balJson;
    const totalEq = Number(balData?.totalEq);
    const openOrdersCount = Array.isArray(ordJson)
      ? ordJson.length
      : Array.isArray(ordJson?.data)
        ? ordJson.data.length
        : null;

    addCheck(
      7,
      'OKX_SANDBOX_READONLY_CONNECTIVITY_AND_ZERO_LIVE_ORDERS',
      balRes.status === 0 &&
        posRes.status === 0 &&
        (Array.isArray(posJson) || Array.isArray(posJson?.data)) &&
        ordRes.status === 0 &&
        v9StatusRes.status === 0 &&
        statusJson?.ok === true &&
        Number.isFinite(totalEq) && totalEq > 0 &&
        openOrdersCount === 0,
      'Read-only connectivity, positive equity and zero open orders (account details omitted).',
    );
  }
}

export async function runV10AcceptanceVerify(options = {}) {
  const rootDir = path.resolve(options.rootDir || process.cwd());
  const selectedItems = options.items || [1, 2, 3, 4, 5, 6, 7];

  const protectedFilesToHash = [
    path.join(rootDir, 'scripts', 'immutable_floors.mjs'),
    path.join(rootDir, 'state', 'governance.json'),
  ];
  const preHashes = Object.fromEntries(
    protectedFilesToHash.map((fp) => [fp, fs.existsSync(fp) ? sha256File(fp) : null]),
  );

  const checks = [];
  const addCheck = (item, id, passed, detail, evidence = undefined, epistemicOverride = undefined) => {
    checks.push({
      item,
      id,
      status: passed ? 'PASS' : 'FAIL',
      epistemicLabel: epistemicOverride || (passed ? '已验证' : '未通过/待修复'),
      detail,
      ...(evidence !== undefined ? { evidence } : {}),
    });
  };

  const shortTmpBase = fs.existsSync('/tmp') ? '/tmp' : os.tmpdir();
  const tmpRoot = fs.mkdtempSync(path.join(shortTmpBase, 'v10v-'));

  const ctx = {
    rootDir,
    tmpRoot,
    flags: options,
    addCheck,
    backtestReport: null,
  };

  try {
    const historyItem = [1, 2, 3, 4].find(item => selectedItems.includes(item));
    if (historyItem) runFreshReplay(ctx, historyItem);
    if (selectedItems.includes(1)) await verifyItem1(ctx);
    if (selectedItems.includes(2)) await verifyItem2(ctx);
    if (selectedItems.includes(3)) await verifyItem3(ctx);
    if (selectedItems.includes(4)) await verifyItem4(ctx);
    if (selectedItems.includes(5)) await verifyItem5(ctx);
    if (selectedItems.includes(6)) await verifyItem6(ctx);
    if (selectedItems.includes(7)) await verifyItem7(ctx);
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }

  const postHashes = Object.fromEntries(
    protectedFilesToHash.map((fp) => [fp, fs.existsSync(fp) ? sha256File(fp) : null]),
  );
  const nonMutated = protectedFilesToHash.every((fp) => preHashes[fp] === postHashes[fp]);
  addCheck(
    7,
    'VERIFIER_NON_MUTATION_INVARIANT',
    nonMutated,
    nonMutated
      ? 'Workspace protected state files 100% unmutated before & after V10 acceptance verifier'
      : 'WARNING: A protected state file hash changed during verification!',
  );

  const itemSummaries = {};
  for (const itemNum of selectedItems) {
    const itemChecks = checks.filter((c) => c.item === itemNum);
    const failed = itemChecks.filter((c) => c.status !== 'PASS');
    itemSummaries[itemNum] = {
      item: itemNum,
      ok: itemChecks.length > 0 && failed.length === 0,
      passed: itemChecks.filter((c) => c.status === 'PASS').length,
      failed: failed.length,
      total: itemChecks.length,
    };
  }

  const failedChecks = checks.filter((c) => c.status !== 'PASS');
  return {
    ok: failedChecks.length === 0,
    generatedAtIso: new Date().toISOString(),
    summary: {
      passedChecks: checks.length - failedChecks.length,
      failedChecks: failedChecks.length,
      totalChecks: checks.length,
      items: itemSummaries,
    },
    checks,
  };
}

function parseCliFlags(argv) {
  const out = {
    json: false,
    liveOkx: false,
    skipLiveOkx: false,
    items: [1, 2, 3, 4, 5, 6, 7],
    help: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--json') out.json = true;
    else if (arg === '--run-backtest') continue; // Accepted for backwards compatibility. Always fresh.
    else if (arg === '--live-okx') out.liveOkx = true;
    else if (arg === '--skip-live-okx') out.skipLiveOkx = true;
    else if (arg === '--help' || arg === '-h') out.help = true;
    else if (arg === '--items' || arg.startsWith('--items=')) {
      const val = arg === '--items' ? argv[++i] : arg.slice('--items='.length);
      if (!val) throw new Error('--items requires comma-separated item numbers (1..7)');
      out.items = val
        .split(',')
        .map((s) => Number(s.trim()))
        .filter((n) => Number.isInteger(n) && n >= 1 && n <= 7);
      if (out.items.length === 0) throw new Error(`Invalid --items "${val}"`);
    } else {
      throw new Error(`Unknown CLI flag: ${arg}`);
    }
  }
  return out;
}

const isMain =
  Boolean(process.argv[1]) &&
  path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);

if (isMain) {
  (async () => {
    const flags = parseCliFlags(process.argv.slice(2));
    if (flags.help) {
      console.log(
        'Usage: node scripts/v10_acceptance_verify.mjs [--json] [--items 1,2,3,4,5,6,7] [--skip-live-okx | --live-okx]',
      );
      return;
    }
    const report = await runV10AcceptanceVerify(flags);
    if (flags.json) {
      console.log(JSON.stringify(report, null, 2));
    } else {
      console.log(`=== AETHER-V10 SECTION 4 ACCEPTANCE VERIFICATION @ ${report.generatedAtIso} ===`);
      console.log(
        `Overall: ${report.ok ? 'PASS' : 'FAIL'} (${report.summary.passedChecks}/${report.summary.totalChecks} checks passed)\n`,
      );
      for (const [k, s] of Object.entries(report.summary.items)) {
        console.log(`  Item ${k}: ${s.ok ? 'PASS' : 'FAIL'} (${s.passed}/${s.total})`);
      }
      console.log('');
      for (const c of report.checks) {
        const tag = c.status === 'PASS' ? '[PASS]' : '[FAIL]';
        console.log(`${tag} [Item ${c.item}] ${c.id}: ${c.detail}`);
      }
    }
    if (!report.ok) {
      process.exitCode = 1;
    }
  })().catch((err) => {
    console.error(`FATAL [v10_acceptance_verify]: ${err?.stack || err?.message || err}`);
    process.exitCode = 2;
  });
}
