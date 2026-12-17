#!/usr/bin/env node
/**
 * AETHER-V10 Independent Acceptance Backtest & 4H Rolling Self-Evolution Replay Engine
 * Covers Section 4.1, 4.2, 4.3, 4.4 of docs/V10_REQUIREMENTS.md.
 *
 * Strictly independent harness (zero duplicated strategy logic):
 * - Loads prepared V9BARS01 history + funding or a complete legacy local cache
 *   across all 24 whitelisted swaps.
 * - Defines exact 180-day out-of-sample window `[T_max - 180d, T_max]` (`4,320` 1H bars, `1,080` 4H closes,
 *   `540` 8H funding settlements), using `< T_max - 180d` strictly for causal warmup & rolling in-sample training.
 * - Spawns an isolated `v9-kernel serve` Unix Domain Socket server in `/tmp/v10_bt_<pid>` (never touching live state during run).
 * - Enforces strict intra-bar STOP-LOSS FIRST execution, 0.05%/side taker fee (0.10% RT), 3 bps adverse slippage
 *   on entry, stop-loss, and proactive exit fills, and 8H funding settlements (`00:00 / 08:00 / 16:00 UTC`).
 * - Runs Mode A (Frozen Initial Parameters) AND Mode B (Full 4H Rolling + Daily 24H + Regime-Shift Self-Evolution
 *   with Champion/Challenger, Shadow Validation, and Auto-Rollback).
 * - Runs physical file-truncation zero-lookahead proof AND independent per-bar/per-trade Acceptance 1–4 invariant audits.
 */

import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';

import {
  IMMUTABLE_FLOORS,
  getImmutableFloorsSha256,
  verifyImmutableFloorsIntegrity,
} from '../scripts/immutable_floors.mjs';
import { verifyHistory } from '../scripts/prepare_history.mjs';

export const V9BARS_MAGIC = 'V9BARS01';
export const V9BARS_HEADER_BYTES = 64;
export const V9BARS_RECORD_BYTES = 64;

export const PERIOD_15M_MS = 900_000;
export const PERIOD_1H_MS = 3_600_000;
export const PERIOD_4H_MS = 14_400_000;
export const PERIOD_8H_MS = 28_800_000;
export const DAY_MS = 86_400_000;

export const TAKER_FEE_RATE = 0.0005; // 0.05% per side = 0.10% round-trip
export const ADVERSE_SLIPPAGE_BPS = 3.0; // 3.0 bps adverse fill slippage on entry, SL, and market exits
export const ADVERSE_SLIPPAGE_RATE = ADVERSE_SLIPPAGE_BPS * 1e-4; // 0.0003
export const L2_TOP_BOOK_SPREAD_BPS = 3.0; // 3.0 bps top-of-book bid/ask spread around causal close
export const L2_HALF_SPREAD_RATE = (L2_TOP_BOOK_SPREAD_BPS * 0.5) * 1e-4; // 0.00015
export const DEFAULT_MMR_PROXY = 0.006;

// Hard Risk Ceilings from Section 2.1–2.3 & scripts/immutable_floors.mjs (Zero Relaxation, 0% Positive Overage!)
export const ULP_EPS = 1e-9; // IEEE-754 floating-point rounding ULP only (0% positive budget overage)
export const HARD_CAPS = Object.freeze({
  expectedFloorsSha256: 'e7744772c24784a921ab49237e60b680d59111d4db9eda4d8a6ed1709f9f16af',
  routineRiskCapPct: 0.030,
  aplusRiskCapPct: 0.045,
  ddTier1Pct: 8.0,
  ddTier1RiskCapPct: 0.020,
  ddTier1MaxLeverage: 3,
  ddTier2Pct: 12.0,
  ddTier2RiskCapPct: 0.010, // strictly halved from <= 2.0% tier-1 cap (`0.010` = 1.0%, A+ only, <= 3x lev)
  ddTier3CloseOnlyPct: 15.0,
  maxDrawdownHaltPct: 20.0,
  maxSingleMarginLossPct: 0.200,
  minLeverage: 1,
  maxLeverage: 5,
  minLiqSafetyRatio: 2.2,
  maxTotalSlots: 6,
  maxCryptoSlots: 2,
  maxUsEquitySlots: 4,
  maxMetalsSlots: 2,
  maxTotalOpenRiskPct: 0.120,
  maxCryptoBetaSameSidePct: 0.090,
  maxTotalMarginPct: 0.700,
  stoplossStreakCount: 2,
  stoplossStreakWindowMs: 36 * PERIOD_1H_MS,
});

// Exact Section 3.3 single-step evolution delta upper bounds (matches `rust-core/src/wfo.rs` MAX_STEP_DELTA_*)
export const MAX_ALLOWED_STEP_DELTAS = Object.freeze({
  minReadiness: 4.0,
  aplusMinReadiness: 4.0,
  alphaWeight: 0.101, // 0.10 + simplex normalization rounding tolerance
  slAtrMult1h: 0.35,
  baseRiskPct: 0.004,
  aplusRiskPct: 0.004,
  beTriggerR: 0.15,
  trailAtrMult: 0.30,
  stallBars4h: 2,
  invalidationR: 0.12,
});

export const ACTIVE_SWAPS = Object.freeze([
  { idx: 0, instId: 'BTC-USDT-SWAP', base: 'BTC', group: 'CRYPTO', cluster: 'CRYPTO_MAJOR', isCryptoBeta: true, ctVal: 0.01, lotSz: 0.01, minSz: 0.01, tickSz: 0.1, maxLever: 5 },
  { idx: 1, instId: 'ETH-USDT-SWAP', base: 'ETH', group: 'CRYPTO', cluster: 'CRYPTO_MAJOR', isCryptoBeta: true, ctVal: 0.1, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 2, instId: 'SOL-USDT-SWAP', base: 'SOL', group: 'CRYPTO', cluster: 'CRYPTO_MAJOR', isCryptoBeta: true, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 3, instId: 'DOGE-USDT-SWAP', base: 'DOGE', group: 'CRYPTO', cluster: 'CRYPTO_MAJOR', isCryptoBeta: true, ctVal: 1000.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.00001, maxLever: 5 },
  { idx: 4, instId: 'XAU-USDT-SWAP', base: 'XAU', group: 'METALS', cluster: 'METALS', isCryptoBeta: false, ctVal: 0.001, lotSz: 1.0, minSz: 1.0, tickSz: 0.1, maxLever: 5 },
  { idx: 5, instId: 'XAG-USDT-SWAP', base: 'XAG', group: 'METALS', cluster: 'METALS', isCryptoBeta: false, ctVal: 0.01, lotSz: 1.0, minSz: 1.0, tickSz: 0.01, maxLever: 5 },
  { idx: 6, instId: 'QQQ-USDT-SWAP', base: 'QQQ', group: 'US_EQUITY', cluster: 'US_INDEX', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 7, instId: 'SPY-USDT-SWAP', base: 'SPY', group: 'US_EQUITY', cluster: 'US_INDEX', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 8, instId: 'NVDA-USDT-SWAP', base: 'NVDA', group: 'US_EQUITY', cluster: 'AI_SEMI', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 9, instId: 'MU-USDT-SWAP', base: 'MU', group: 'US_EQUITY', cluster: 'AI_SEMI', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 10, instId: 'MSTR-USDT-SWAP', base: 'MSTR', group: 'US_EQUITY', cluster: 'CRYPTO_EQUITY', isCryptoBeta: true, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 11, instId: 'INTC-USDT-SWAP', base: 'INTC', group: 'US_EQUITY', cluster: 'AI_SEMI', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.1, minSz: 0.1, tickSz: 0.01, maxLever: 5 },
  { idx: 12, instId: 'AMD-USDT-SWAP', base: 'AMD', group: 'US_EQUITY', cluster: 'AI_SEMI', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 13, instId: 'GOOGL-USDT-SWAP', base: 'GOOGL', group: 'US_EQUITY', cluster: 'MEGA_TECH', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 14, instId: 'TSLA-USDT-SWAP', base: 'TSLA', group: 'US_EQUITY', cluster: 'MEGA_TECH', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 15, instId: 'MRVL-USDT-SWAP', base: 'MRVL', group: 'US_EQUITY', cluster: 'AI_SEMI', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 16, instId: 'AAPL-USDT-SWAP', base: 'AAPL', group: 'US_EQUITY', cluster: 'MEGA_TECH', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 17, instId: 'TSM-USDT-SWAP', base: 'TSM', group: 'US_EQUITY', cluster: 'AI_SEMI', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 18, instId: 'ORCL-USDT-SWAP', base: 'ORCL', group: 'US_EQUITY', cluster: 'MEGA_TECH', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 19, instId: 'AVGO-USDT-SWAP', base: 'AVGO', group: 'US_EQUITY', cluster: 'AI_SEMI', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 20, instId: 'META-USDT-SWAP', base: 'META', group: 'US_EQUITY', cluster: 'MEGA_TECH', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 21, instId: 'AMZN-USDT-SWAP', base: 'AMZN', group: 'US_EQUITY', cluster: 'MEGA_TECH', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 22, instId: 'MSFT-USDT-SWAP', base: 'MSFT', group: 'US_EQUITY', cluster: 'MEGA_TECH', isCryptoBeta: false, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
  { idx: 23, instId: 'COIN-USDT-SWAP', base: 'COIN', group: 'US_EQUITY', cluster: 'CRYPTO_EQUITY', isCryptoBeta: true, ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, maxLever: 5 },
]);

const ALPHA_NAMES = ['INTRADAY_MOMENTUM', 'PULLBACK_RECLAIM', 'SQUEEZE_IGNITION', 'TREND_CORE', 'CLUSTER_RV'];
const SPEC_BY_ID = new Map(ACTIVE_SWAPS.map((s) => [s.instId, s]));

// ============================================================================
// Decimal-Safe Tick Rounding & Math Helpers
// ============================================================================

function stepScale(step) {
  for (let d = 0; d <= 10; d++) {
    const scale = 10 ** d;
    const scaled = step * scale;
    const rounded = Math.round(scaled);
    if (rounded > 0 && Math.abs(scaled - rounded) <= 1e-7) {
      return { scale, stepInt: rounded };
    }
  }
  return { scale: 1e8, stepInt: Math.max(1, Math.round(step * 1e8)) };
}

export function floorToTick(px, tickSz) {
  if (!Number.isFinite(px) || px <= 0 || !Number.isFinite(tickSz) || tickSz <= 0) return px;
  const { scale, stepInt } = stepScale(tickSz);
  const q = (px * scale) / stepInt;
  const near = Math.round(q);
  const units = Math.abs(q - near) <= 1e-10 ? near : Math.floor(q);
  return Math.max(tickSz, (units * stepInt) / scale);
}

export function ceilToTick(px, tickSz) {
  if (!Number.isFinite(px) || px <= 0 || !Number.isFinite(tickSz) || tickSz <= 0) return px;
  const { scale, stepInt } = stepScale(tickSz);
  const q = (px * scale) / stepInt;
  const near = Math.round(q);
  const units = Math.abs(q - near) <= 1e-10 ? near : Math.ceil(q);
  return Math.max(tickSz, (units * stepInt) / scale);
}

function roundNum(val, digits = 6) {
  if (!Number.isFinite(val)) return 0;
  return Number(val.toFixed(digits));
}

function sha256File(filePath) {
  return createHash('sha256').update(fs.readFileSync(filePath)).digest('hex');
}

/**
 * Binary search for count of closed bars satisfying `bar.tsMs + periodMs <= cutoffTsMs`.
 */
export function countClosedBarsUpTo(tsArr, periodMs, cutoffTsMs) {
  let lo = 0;
  let hi = tsArr.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (tsArr[mid] + periodMs <= cutoffTsMs) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  return lo;
}

// ============================================================================
// V9BARS01 Binary Reader & Physical Truncated Writer
// ============================================================================

export function readV9BarsBin(filePath) {
  const buf = fs.readFileSync(filePath);
  if (buf.length < V9BARS_HEADER_BYTES) {
    throw new Error(`V9BARS01 file too short (${buf.length} bytes): ${filePath}`);
  }
  const magic = buf.subarray(0, 8).toString('ascii');
  if (magic !== V9BARS_MAGIC) {
    throw new Error(`Invalid V9BARS01 magic "${magic}" in ${filePath}`);
  }
  const version = buf.readUInt32LE(8);
  if (version !== 1) {
    throw new Error(`Unsupported V9BARS01 version ${version} in ${filePath}`);
  }
  const periodMs = buf.readUInt32LE(12);
  const count = Number(buf.readBigUInt64LE(16));
  const expectedBytes = V9BARS_HEADER_BYTES + count * V9BARS_RECORD_BYTES;
  if (buf.length !== expectedBytes) {
    throw new Error(`V9BARS01 size mismatch in ${filePath}: expected ${expectedBytes}, got ${buf.length}`);
  }

  const tsMs = new Float64Array(count);
  const open = new Float64Array(count);
  const high = new Float64Array(count);
  const low = new Float64Array(count);
  const close = new Float64Array(count);
  const vol = new Float64Array(count);
  const oiUsd = new Float64Array(count);
  const fundingRate = new Float64Array(count);

  let prevTs = -Infinity;
  for (let i = 0; i < count; i++) {
    const off = V9BARS_HEADER_BYTES + i * V9BARS_RECORD_BYTES;
    const t = Number(buf.readBigInt64LE(off));
    if (t <= prevTs) {
      throw new Error(`Non-ascending timestamp at index ${i} (${t} <= ${prevTs}) in ${filePath}`);
    }
    prevTs = t;
    tsMs[i] = t;
    open[i] = buf.readDoubleLE(off + 8);
    high[i] = buf.readDoubleLE(off + 16);
    low[i] = buf.readDoubleLE(off + 24);
    close[i] = buf.readDoubleLE(off + 32);
    vol[i] = buf.readDoubleLE(off + 40);
    oiUsd[i] = buf.readDoubleLE(off + 48);
    fundingRate[i] = buf.readDoubleLE(off + 56);
  }

  return { periodMs, count, tsMs, open, high, low, close, vol, oiUsd, fundingRate, rawBuffer: buf };
}

/**
 * Writes physically truncated V9BARS01 files keeping ONLY closed bars (`ts_ms + period_ms <= cutoffTsMs`).
 * Used to prove 0.000000 bits of future data leakage in `scan` and `evolve`.
 */
export function writeTruncatedV9BarsDir(srcBarsDir, dstBarsDir, cutoffTsMs) {
  fs.mkdirSync(dstBarsDir, { recursive: true });
  const files = fs.readdirSync(srcBarsDir).filter((f) => f.endsWith('.bin'));
  for (const fname of files) {
    const srcBuf = fs.readFileSync(path.join(srcBarsDir, fname));
    if (srcBuf.length < V9BARS_HEADER_BYTES) continue;
    const periodMs = srcBuf.readUInt32LE(12);
    const count = Number(srcBuf.readBigUInt64LE(16));
    let keep = 0;
    for (let i = 0; i < count; i++) {
      const off = V9BARS_HEADER_BYTES + i * V9BARS_RECORD_BYTES;
      const ts = Number(srcBuf.readBigInt64LE(off));
      if (ts + periodMs <= cutoffTsMs) {
        keep = i + 1;
      } else {
        break;
      }
    }
    const outBytes = V9BARS_HEADER_BYTES + keep * V9BARS_RECORD_BYTES;
    const outBuf = Buffer.allocUnsafe(outBytes);
    srcBuf.copy(outBuf, 0, 0, outBytes);
    outBuf.writeBigUInt64LE(BigInt(keep), 16);
    fs.writeFileSync(path.join(dstBarsDir, fname), outBuf);
  }
}

const historyHint = 'Run "npm run history" for the 180-day dataset or "npm run verify:offline" without market data.';

export function resolveHistory(rootDir, opts = {}) {
  const dir = path.join(rootDir, 'data/history/v10');
  // Never mix a prepared dataset with the changing runtime cache.
  if (!opts.barsDir && !opts.candlesDir && fs.existsSync(dir)) {
    const manifest = verifyHistory(dir);
    return {
      barsDir: path.join(dir, 'bars'),
      candlesDir: path.join(dir, 'candles'),
      manifest,
    };
  }
  return {
    barsDir: path.resolve(rootDir, opts.barsDir || 'data/v9/bars'),
    candlesDir: path.resolve(rootDir, opts.candlesDir || 'data/candles'),
  };
}

function validateSeries(series, period, label, minCount) {
  if (series.periodMs !== period || series.count < minCount) {
    throw new Error(`${label} needs at least ${minCount} bars of ${period} ms, got ${series.count} of ${series.periodMs} ms. ${historyHint}`);
  }
  for (let i = 0; i < series.count; i++) {
    const ts = series.tsMs[i];
    if (ts % period || (i && ts !== series.tsMs[i - 1] + period)) {
      throw new Error(`${label} has a gap or misaligned timestamp at index ${i}. ${historyHint}`);
    }
  }
}

export function loadHistoricalDataset(barsDir, candlesDir, oosDays = 180) {
  if (!Number.isSafeInteger(oosDays) || oosDays <= 0) throw new Error('Expected a positive integer number of days.');
  // Cross-verify 24 whitelisted swaps against scripts/immutable_floors.mjs
  const floorSwaps = IMMUTABLE_FLOORS.universe.activeSwaps;
  const floorBeta = new Set(IMMUTABLE_FLOORS.universe.cryptoBetaSwaps);
  if (floorSwaps.length !== ACTIVE_SWAPS.length) {
    throw new Error(`Universe length mismatch vs IMMUTABLE_FLOORS (${ACTIVE_SWAPS.length} vs ${floorSwaps.length})`);
  }
  for (let i = 0; i < ACTIVE_SWAPS.length; i++) {
    if (ACTIVE_SWAPS[i].instId !== floorSwaps[i]) {
      throw new Error(`Universe order mismatch at ${i}: ${ACTIVE_SWAPS[i].instId} vs ${floorSwaps[i]}`);
    }
    if (ACTIVE_SWAPS[i].isCryptoBeta !== floorBeta.has(ACTIVE_SWAPS[i].instId)) {
      throw new Error(`CryptoBeta flag mismatch on ${ACTIVE_SWAPS[i].instId}`);
    }
  }

  const bySymbol = new Array(ACTIVE_SWAPS.length);
  let commonMaxClose1h = Infinity;
  let commonMaxClose4h = Infinity;

  for (const spec of ACTIVE_SWAPS) {
    const p1h = path.join(barsDir, `${spec.instId}_1H.bin`);
    const p4h = path.join(barsDir, `${spec.instId}_4H.bin`);
    const p15m = path.join(barsDir, `${spec.instId}_15m.bin`);

    if (!fs.existsSync(p1h) || !fs.existsSync(p4h)) {
      throw new Error(`Missing 1H or 4H history for ${spec.instId}. ${historyHint}`);
    }
    const s1h = readV9BarsBin(p1h);
    const s4h = readV9BarsBin(p4h);
    const s15m = fs.existsSync(p15m)
      ? readV9BarsBin(p15m)
      : { periodMs: PERIOD_15M_MS, count: 0, tsMs: new Float64Array(0), open: new Float64Array(0), high: new Float64Array(0), low: new Float64Array(0), close: new Float64Array(0), vol: new Float64Array(0), oiUsd: new Float64Array(0), fundingRate: new Float64Array(0) };

    validateSeries(s1h, PERIOD_1H_MS, `${spec.instId} 1H`, 24 * oosDays);
    validateSeries(s4h, PERIOD_4H_MS, `${spec.instId} 4H`, spec.idx === 0 ? 6 * oosDays + 24 : 121);
    if (s15m.count) validateSeries(s15m, PERIOD_15M_MS, `${spec.instId} 15m`, 1);

    const maxClose1h = s1h.tsMs[s1h.count - 1] + s1h.periodMs;
    const maxClose4h = s4h.tsMs[s4h.count - 1] + s4h.periodMs;
    commonMaxClose1h = Math.min(commonMaxClose1h, maxClose1h);
    commonMaxClose4h = Math.min(commonMaxClose4h, maxClose4h);

    // Build exact 1H bar start-ts -> index lookup map and 8H funding settlement map
    const bar1hByOpenTs = new Map();
    for (let i = 0; i < s1h.count; i++) {
      bar1hByOpenTs.set(s1h.tsMs[i], i);
    }

    const fundingBySettlementTs = new Map();
    const fundingJsonPath = path.join(candlesDir, `${spec.instId}_funding.json`);
    if (fs.existsSync(fundingJsonPath)) {
      try {
        const doc = JSON.parse(fs.readFileSync(fundingJsonPath, 'utf8'));
        const rows = Array.isArray(doc) ? doc : (doc.rates || doc.rows || []);
        for (const row of rows) {
          const ts = Number(row.ts ?? row.fundingTime ?? row[0]);
          const rate = Number(row.rate ?? row.fundingRate ?? row[1]);
          if (Number.isFinite(ts) && ts > 0 && Number.isFinite(rate)) {
            fundingBySettlementTs.set(ts, rate);
          }
        }
      } catch {
        throw new Error(`Invalid funding data for ${spec.instId}. ${historyHint}`);
      }
    }

    bySymbol[spec.idx] = {
      spec,
      s1h,
      s4h,
      s15m,
      bar1hByOpenTs,
      fundingBySettlementTs,
      maxClose1h,
      maxClose4h,
    };
  }

  // Synchronized latest 4H-aligned closed timestamp across all 24 swaps (both 1H and 4H closed)
  const rawMaxTs = Math.min(commonMaxClose1h, commonMaxClose4h);
  const endTsMs = Math.floor(rawMaxTs / PERIOD_4H_MS) * PERIOD_4H_MS;
  const startTsMs = endTsMs - oosDays * DAY_MS;

  // Build 1H bar close timeline `(startTsMs, endTsMs]` (`4,320` steps for 180d)
  const timelineCloseTs = [];
  for (let t = startTsMs + PERIOD_1H_MS; t <= endTsMs; t += PERIOD_1H_MS) {
    timelineCloseTs.push(t);
  }

  const symbolCoverage = bySymbol.map((entry) => {
    const warmup1h = countClosedBarsUpTo(entry.s1h.tsMs, entry.s1h.periodMs, startTsMs);
    const warmup4h = countClosedBarsUpTo(entry.s4h.tsMs, entry.s4h.periodMs, startTsMs);
    if (entry.s1h.tsMs[0] > startTsMs || (entry.spec.idx === 0 && warmup4h < 24)) {
      throw new Error(`${entry.spec.instId} does not cover the shared replay window and BTC warm-up. ${historyHint}`);
    }
    let realFundingInWindow = 0;
    for (let t = startTsMs + PERIOD_1H_MS; t <= endTsMs; t += PERIOD_1H_MS) {
      if (t % PERIOD_8H_MS === 0) {
        if (entry.fundingBySettlementTs.has(t)) {
          realFundingInWindow++;
        } else {
          const idx1 = countClosedBarsUpTo(entry.s1h.tsMs, entry.s1h.periodMs, t) - 1;
          if (idx1 >= 0 && entry.s1h.fundingRate[idx1] !== 0) realFundingInWindow++;
        }
      }
    }
    return {
      instId: entry.spec.instId,
      group: entry.spec.group,
      cluster: entry.spec.cluster,
      isCryptoBeta: entry.spec.isCryptoBeta,
      bars1h: entry.s1h.count,
      bars4h: entry.s4h.count,
      bars15m: entry.s15m.count,
      minTs1hIso: new Date(entry.s1h.tsMs[0]).toISOString(),
      maxClose1hIso: new Date(entry.maxClose1h).toISOString(),
      minTs4hIso: new Date(entry.s4h.tsMs[0]).toISOString(),
      maxClose4hIso: new Date(entry.maxClose4h).toISOString(),
      preWindowWarmup1hBars: warmup1h,
      preWindowWarmup4hBars: warmup4h,
      realFundingPointsInWindow: realFundingInWindow,
    };
  });

  return {
    bySymbol,
    startTsMs,
    endTsMs,
    oosDays,
    timelineCloseTs,
    symbolCoverage,
  };
}

// ============================================================================
// Persistent Unix Domain Socket Client & Isolated Kernel Process Manager
// ============================================================================

class KernelUdsClient {
  constructor(socketPath) {
    this.socketPath = socketPath;
    this.socket = null;
    this.buffer = '';
    this.pendingQueue = [];
  }

  async connect(timeoutMs = 5000) {
    const deadline = Date.now() + timeoutMs;
    let lastErr = null;
    while (Date.now() < deadline) {
      try {
        await this._connectOnce();
        return;
      } catch (err) {
        lastErr = err;
        await new Promise((r) => setTimeout(r, 40));
      }
    }
    throw new Error(`Timed out connecting to v9-kernel UDS at ${this.socketPath}: ${lastErr?.message || 'unknown'}`);
  }

  _connectOnce() {
    return new Promise((resolve, reject) => {
      const sock = net.createConnection(this.socketPath);
      sock.setEncoding('utf8');
      const onError = (err) => {
        sock.destroy();
        reject(err);
      };
      sock.once('error', onError);
      sock.once('connect', () => {
        sock.removeListener('error', onError);
        this.socket = sock;
        sock.on('data', (chunk) => this._onData(chunk));
        sock.on('error', (err) => this._failAll(err));
        sock.on('close', () => this._failAll(new Error('v9-kernel UDS socket closed unexpectedly')));
        resolve();
      });
    });
  }

  _onData(chunk) {
    this.buffer += chunk;
    let nlIdx;
    while ((nlIdx = this.buffer.indexOf('\n')) !== -1) {
      const line = this.buffer.slice(0, nlIdx).trim();
      this.buffer = this.buffer.slice(nlIdx + 1);
      if (!line) continue;
      const waiter = this.pendingQueue.shift();
      if (!waiter) continue;
      try {
        waiter.resolve(JSON.parse(line));
      } catch (err) {
        waiter.reject(new Error(`Failed parsing kernel JSON response: ${err.message} | raw=${line.slice(0, 200)}`));
      }
    }
  }

  _failAll(err) {
    while (this.pendingQueue.length > 0) {
      this.pendingQueue.shift().reject(err);
    }
  }

  request(payload) {
    return new Promise((resolve, reject) => {
      if (!this.socket || this.socket.destroyed) {
        reject(new Error('Kernel UDS socket is not connected'));
        return;
      }
      this.pendingQueue.push({ resolve, reject });
      this.socket.write(`${JSON.stringify(payload)}\n`);
    });
  }

  close() {
    if (this.socket && !this.socket.destroyed) {
      this.socket.end();
      this.socket.destroy();
    }
    this.socket = null;
  }
}

async function withIsolatedKernel({ kernelBin, barsDir, floorsPath, stateDir }, fn) {
  fs.mkdirSync(stateDir, { recursive: true });
  const socketPath = path.join(stateDir, 'k.sock');
  const child = spawn(
    kernelBin,
    [
      'serve',
      '--bars-dir',
      barsDir,
      '--state-dir',
      stateDir,
      '--socket',
      socketPath,
      '--floors-path',
      floorsPath,
    ],
    { stdio: ['ignore', 'pipe', 'pipe'] },
  );

  let stderrBuf = '';
  child.stderr.on('data', (d) => {
    stderrBuf += d.toString('utf8');
  });

  const client = new KernelUdsClient(socketPath);
  const cleanup = () => {
    client.close();
    if (!child.killed) {
      try {
        child.kill('SIGTERM');
      } catch {
        // ignore
      }
    }
  };

  process.once('exit', cleanup);
  try {
    await client.connect(8000);
    const ping = await client.request({ cmd: 'ping' });
    if (!ping?.ok || !ping?.floorsOk) {
      throw new Error(`Kernel boot ping failed: ${JSON.stringify(ping)} stderr=${stderrBuf}`);
    }
    return await fn({ client, stateDir, socketPath, ping });
  } finally {
    process.removeListener('exit', cleanup);
    cleanup();
    await new Promise((resolve) => {
      if (child.exitCode !== null || child.signalCode !== null) {
        resolve();
        return;
      }
      child.once('exit', () => resolve());
      setTimeout(() => {
        try {
          child.kill('SIGKILL');
        } catch {
          // ignore
        }
        resolve();
      }, 300);
    });
  }
}

// ============================================================================
// Causal Quote Construction & Independent Risk Invariant Math
// ============================================================================

function buildCausalQuotesAt(dataset, cutoffTsMs) {
  const quotes = {};
  let btc1hRetPct = 0;
  let maxAbs1hZ = 0;

  for (const entry of dataset.bySymbol) {
    const { spec, s1h, s4h, fundingBySettlementTs } = entry;
    const end1h = countClosedBarsUpTo(s1h.tsMs, s1h.periodMs, cutoffTsMs);
    const end4h = countClosedBarsUpTo(s4h.tsMs, s4h.periodMs, cutoffTsMs);

    let closePx = 0;
    let barCloseTs = cutoffTsMs;
    let open24h = 0;
    let fundingRate = 0;

    if (end1h > 0) {
      const lastIdx = end1h - 1;
      closePx = s1h.close[lastIdx];
      barCloseTs = s1h.tsMs[lastIdx] + s1h.periodMs;
      const idx24 = Math.max(0, lastIdx - 24);
      open24h = s1h.close[idx24] > 0 ? s1h.close[idx24] : closePx;

      if (end1h >= 25 && s1h.close[lastIdx - 1] > 0) {
        const ret1h = ((closePx - s1h.close[lastIdx - 1]) / s1h.close[lastIdx - 1]) * 100;
        if (spec.idx === 0) btc1hRetPct = ret1h;
        // Normalize 1H return strictly against causal 24-bar 1H True-Range ATR% `[lastIdx-24..lastIdx-1]`
        let trPctSum = 0;
        let trCount = 0;
        for (let j = lastIdx - 24; j <= lastIdx - 1; j++) {
          const cRef = j > 0 && s1h.close[j - 1] > 0 ? s1h.close[j - 1] : s1h.close[j];
          if (cRef <= 0) continue;
          const hl = s1h.high[j] - s1h.low[j];
          const hc = Math.abs(s1h.high[j] - cRef);
          const lc = Math.abs(s1h.low[j] - cRef);
          const trPct = (Math.max(hl, hc, lc) / cRef) * 100;
          if (trPct > 0.02) {
            trPctSum += trPct;
            trCount++;
          }
        }
        if (trCount >= 12) {
          const floorAtrPct = spec.cluster === 'US_INDEX' || spec.group === 'METALS' ? 0.30 : 0.50;
          const atr24Pct = Math.max(floorAtrPct, trPctSum / trCount);
          maxAbs1hZ = Math.max(maxAbs1hZ, Math.abs(ret1h) / atr24Pct);
        }
      }

      for (let k = lastIdx; k >= Math.max(0, lastIdx - 8); k--) {
        if (s1h.fundingRate[k] !== 0) {
          fundingRate = s1h.fundingRate[k];
          break;
        }
      }
    } else if (end4h > 0) {
      const lastIdx = end4h - 1;
      closePx = s4h.close[lastIdx];
      barCloseTs = s4h.tsMs[lastIdx] + s4h.periodMs;
      const idx24 = Math.max(0, lastIdx - 6);
      open24h = s4h.close[idx24] > 0 ? s4h.close[idx24] : closePx;
      fundingRate = s4h.fundingRate[lastIdx] || 0;
    }

    if (fundingRate === 0 && fundingBySettlementTs.size > 0) {
      const last8hTick = Math.floor(cutoffTsMs / PERIOD_8H_MS) * PERIOD_8H_MS;
      if (fundingBySettlementTs.has(last8hTick)) {
        fundingRate = fundingBySettlementTs.get(last8hTick);
      }
    }

    if (closePx <= 0) continue;

    const halfSpread = Math.max(closePx * L2_HALF_SPREAD_RATE, spec.tickSz * 0.5);
    const bid1 = Math.max(spec.tickSz, floorToTick(closePx - halfSpread, spec.tickSz));
    const ask1 = Math.max(bid1, ceilToTick(closePx + halfSpread, spec.tickSz));

    quotes[spec.instId] = {
      instId: spec.instId,
      bid1,
      ask1,
      bidSz1: 1000.0,
      askSz1: 1000.0,
      depth5BidUsd: 250_000.0,
      depth5AskUsd: 250_000.0,
      markPx: closePx,
      lastPx: closePx,
      open24h,
      fundingRate,
      tsMs: barCloseTs,
    };
  }

  return { quotes, btc1hRetPct, maxAbs1hZ };
}

function resolveFundingRateAt8h(entry, settlementTsMs) {
  if (entry.fundingBySettlementTs.has(settlementTsMs)) {
    return { rate: entry.fundingBySettlementTs.get(settlementTsMs), isReal: true };
  }
  const end1h = countClosedBarsUpTo(entry.s1h.tsMs, entry.s1h.periodMs, settlementTsMs);
  if (end1h > 0) {
    const r = entry.s1h.fundingRate[end1h - 1];
    if (r !== 0) return { rate: r, isReal: true };
  }
  const end4h = countClosedBarsUpTo(entry.s4h.tsMs, entry.s4h.periodMs, settlementTsMs);
  if (end4h > 0) {
    const r = entry.s4h.fundingRate[end4h - 1];
    if (r !== 0) return { rate: r, isReal: true };
  }
  return { rate: 0.0, isReal: false };
}

export function computeIndependentLiqSafety(entryPx, stopDistPx, side, leverage) {
  if (entryPx <= 0 || stopDistPx <= 0 || leverage < 1) return { liqPx: 0, ratio: 0 };
  const cushion = Math.max(0, 1.0 - leverage * DEFAULT_MMR_PROXY);
  const divisor = side === 'long' ? leverage : leverage * (1.0 + DEFAULT_MMR_PROXY);
  const liqDistPx = entryPx * (cushion / divisor);
  const liqPx = side === 'long' ? Math.max(0, entryPx - liqDistPx) : entryPx + liqDistPx;
  return { liqPx, ratio: liqDistPx / stopDistPx };
}

function computePositionOpenRiskUsd(pos, spec) {
  const sideSign = pos.side === 'long' ? 1 : -1;
  // Zero open risk ONLY when 100% covered by mark-price SL at/beyond breakeven + round-trip fees + stop slippage
  const feeSlipBuf = 2 * TAKER_FEE_RATE + ADVERSE_SLIPPAGE_RATE;
  const beSafePx =
    pos.side === 'long'
      ? pos.entryPx * (1 + feeSlipBuf)
      : pos.entryPx * (1 - feeSlipBuf);
  const isBeLocked =
    pos.currentSlPx > 0 &&
    pos.slCoveredContracts >= pos.contracts * 0.999 &&
    (pos.side === 'long' ? pos.currentSlPx >= beSafePx : pos.currentSlPx <= beSafePx);
  if (isBeLocked) return 0.0;

  const adversePriceLoss = Math.max(0, sideSign * (pos.entryPx - pos.currentSlPx)) * pos.contracts * spec.ctVal;
  const feeEst = TAKER_FEE_RATE * (pos.entryPx + pos.currentSlPx) * pos.contracts * spec.ctVal;
  // Note: if SL is slightly favorable (> entryPx) but below feeSlipBuf, only residual fee - lockedGain remains at risk
  if (sideSign * (pos.currentSlPx - pos.entryPx) > 0) {
    const lockedGain = sideSign * (pos.currentSlPx - pos.entryPx) * pos.contracts * spec.ctVal;
    return Math.max(0, feeEst - lockedGain);
  }
  return adversePriceLoss + feeEst;
}

function computePortfolioSnapshot(openPositions, cashEquity, initialEquityUsd, peakUnitNav) {
  let unrealizedPnlUsd = 0;
  let usedMarginUsd = 0;
  let totalSlots = 0;
  let cryptoSlots = 0;
  let usEquitySlots = 0;
  let metalsSlots = 0;
  let openRiskUsd = 0;
  let cryptoBetaLongRiskUsd = 0;
  let cryptoBetaShortRiskUsd = 0;

  for (const pos of openPositions) {
    const spec = SPEC_BY_ID.get(pos.instId);
    const sideSign = pos.side === 'long' ? 1 : -1;
    unrealizedPnlUsd += sideSign * (pos.markPx - pos.entryPx) * pos.contracts * spec.ctVal;
    usedMarginUsd += pos.marginUsd;
    totalSlots++;
    if (spec.group === 'CRYPTO') cryptoSlots++;
    else if (spec.group === 'US_EQUITY') usEquitySlots++;
    else if (spec.group === 'METALS') metalsSlots++;

    const rUsd = computePositionOpenRiskUsd(pos, spec);
    openRiskUsd += rUsd;
    if (spec.isCryptoBeta) {
      if (pos.side === 'long') cryptoBetaLongRiskUsd += rUsd;
      else cryptoBetaShortRiskUsd += rUsd;
    }
  }

  const totalEqUsd = Math.max(0, cashEquity + unrealizedPnlUsd);
  const availUsdtUsd = Math.max(0, totalEqUsd - usedMarginUsd);
  const unitNav = totalEqUsd / initialEquityUsd;
  const nextPeakUnitNav = Math.max(peakUnitNav, unitNav);
  const twrDdPct = nextPeakUnitNav > 0 ? ((nextPeakUnitNav - unitNav) / nextPeakUnitNav) * 100.0 : 0.0;
  const denom = Math.max(totalEqUsd, 1e-9);

  return {
    totalEqUsd,
    availUsdtUsd,
    usedMarginUsd,
    totalMarginPct: usedMarginUsd / denom,
    unitNav,
    peakUnitNav: nextPeakUnitNav,
    twrDdPct,
    totalSlots,
    cryptoSlots,
    usEquitySlots,
    metalsSlots,
    openRiskUsd,
    openRiskPct: openRiskUsd / denom,
    cryptoBetaLongPct: cryptoBetaLongRiskUsd / denom,
    cryptoBetaShortPct: cryptoBetaShortRiskUsd / denom,
  };
}

function dominantAlphaIndex(alphaScores) {
  if (!alphaScores || typeof alphaScores !== 'object') return 0;
  let bestIdx = 0;
  let bestAbs = -1;
  for (let i = 0; i < ALPHA_NAMES.length; i++) {
    const v = Math.abs(Number(alphaScores[ALPHA_NAMES[i]] ?? alphaScores[i] ?? 0));
    if (v > bestAbs) {
      bestAbs = v;
      bestIdx = i;
    }
  }
  return bestIdx;
}

// ============================================================================
// Physical File-Truncation Zero-Lookahead Causality Proof
// ============================================================================

async function runPhysicalCausalityProof({ kernelBin, barsDir, floorsPath, dataset, baseTempDir }) {
  const checkpoints = [
    dataset.startTsMs + 45 * DAY_MS,
    dataset.startTsMs + 135 * DAY_MS,
  ].filter((t) => t > dataset.startTsMs && t < dataset.endTsMs);

  const checks = [];
  let allPassed = true;

  for (let idx = 0; idx < checkpoints.length; idx++) {
    const cutoffTsMs = checkpoints[idx];
    const truncBarsDir = path.join(baseTempDir, `trunc_bars_${idx}`);
    const fullStateDir = path.join(baseTempDir, `proof_full_${idx}`);
    const truncStateDir = path.join(baseTempDir, `proof_trunc_${idx}`);

    writeTruncatedV9BarsDir(barsDir, truncBarsDir, cutoffTsMs);
    const { quotes } = buildCausalQuotesAt(dataset, cutoffTsMs);

    const baseAccount = {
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
    };

    const scanReq = {
      cmd: 'scan',
      nowMs: cutoffTsMs,
      cutoffTsMs,
      allowExtendedHoursUs: true,
      targetMarginUsd: 0,
      account: baseAccount,
      positions: [],
      quotes,
      intel: { generatedAtMs: 0 },
    };

    // Omitted quotes request (`quotes: {}`) to physically prove `rpc.rs:fill_missing_quotes_from_store`
    // never peeks at `series.len() - 1` future bars when quotes are absent!
    const scanOmittedQuotesReq = {
      cmd: 'scan',
      nowMs: cutoffTsMs,
      cutoffTsMs,
      allowExtendedHoursUs: true,
      targetMarginUsd: 0,
      account: baseAccount,
      positions: [],
      quotes: {},
      intel: { generatedAtMs: 0 },
    };

    const evoReq = {
      cmd: 'evolve',
      nowMs: cutoffTsMs,
      cutoffTsMs,
      mode: 'rolling_4h',
      days: 90,
      challengers: 24,
      promote: false,
    };

    const fullRes = await withIsolatedKernel(
      { kernelBin, barsDir, floorsPath, stateDir: fullStateDir },
      async ({ client }) => ({
        scan: await client.request(scanReq),
        scanNoQuotes: await client.request(scanOmittedQuotesReq),
        evolve: await client.request(evoReq),
      }),
    );

    const truncRes = await withIsolatedKernel(
      { kernelBin, barsDir: truncBarsDir, floorsPath, stateDir: truncStateDir },
      async ({ client }) => ({
        scan: await client.request(scanReq),
        scanNoQuotes: await client.request(scanOmittedQuotesReq),
        evolve: await client.request(evoReq),
      }),
    );

    const diffs = [];
    const compareCandidateLists = (label, listFull, listTrunc) => {
      if (listFull.length !== listTrunc.length) {
        diffs.push(`${label}.candidates.length: full=${listFull.length} vs trunc=${listTrunc.length}`);
        return;
      }
      for (let i = 0; i < listFull.length; i++) {
        const a = listFull[i];
        const b = listTrunc[i];
        if (
          a.instId !== b.instId ||
          a.side !== b.side ||
          Math.abs((a.readiness ?? 0) - (b.readiness ?? 0)) > ULP_EPS ||
          Math.abs((a.compositeForecast ?? 0) - (b.compositeForecast ?? 0)) > ULP_EPS ||
          Math.abs((a.sizing?.limitPx ?? 0) - (b.sizing?.limitPx ?? 0)) > ULP_EPS ||
          a.actionable !== b.actionable ||
          a.vetoCode !== b.vetoCode
        ) {
          diffs.push(
            `${label} candidate[${i}] mismatch: full=(${a.instId} ${a.side} px=${a.sizing?.limitPx} r=${a.readiness} f=${a.compositeForecast} act=${a.actionable}) vs trunc=(${b.instId} ${b.side} px=${b.sizing?.limitPx} r=${b.readiness} f=${b.compositeForecast} act=${b.actionable})`,
          );
          break;
        }
      }
    };

    // 1. Compare scan with explicit causal quotes bit-for-bit
    const cFull = fullRes.scan.candidates || [];
    const cTrunc = truncRes.scan.candidates || [];
    compareCandidateLists('scan(explicitQuotes)', cFull, cTrunc);

    // 2. Compare scan with omitted quotes (`quotes: {}`) bit-for-bit (tests `fill_missing_quotes_from_store`)
    const nqFull = fullRes.scanNoQuotes.candidates || [];
    const nqTrunc = truncRes.scanNoQuotes.candidates || [];
    compareCandidateLists('scan(omittedQuotes)', nqFull, nqTrunc);

    // 3. Compare evolve metrics bit-for-bit
    const eFull = fullRes.evolve;
    const eTrunc = truncRes.evolve;
    if (
      eFull?.verdict !== eTrunc?.verdict ||
      eFull?.incumbent?.trades !== eTrunc?.incumbent?.trades ||
      Math.abs((eFull?.incumbent?.totalReturnPct ?? 0) - (eTrunc?.incumbent?.totalReturnPct ?? 0)) > ULP_EPS ||
      eFull?.winner?.genome?.genomeId !== eTrunc?.winner?.genome?.genomeId
    ) {
      diffs.push(
        `evolve mismatch: full=(verdict=${eFull?.verdict} incTrades=${eFull?.incumbent?.trades} incRet=${eFull?.incumbent?.totalReturnPct} winner=${eFull?.winner?.genome?.genomeId}) vs trunc=(verdict=${eTrunc?.verdict} incTrades=${eTrunc?.incumbent?.trades} incRet=${eTrunc?.incumbent?.totalReturnPct} winner=${eTrunc?.winner?.genome?.genomeId})`,
      );
    }

    const passed =
      diffs.length === 0 &&
      Boolean(fullRes.scan.ok) &&
      Boolean(fullRes.scanNoQuotes.ok) &&
      Boolean(eFull?.ok);
    if (!passed) allPassed = false;
    checks.push({
      cutoffTsMs,
      cutoffIso: new Date(cutoffTsMs).toISOString(),
      passed,
      candidatesCompared: cFull.length,
      omittedQuotesCandidatesCompared: nqFull.length,
      evolveIncumbentTrades: eFull?.incumbent?.trades ?? null,
      diffs,
    });

    fs.rmSync(truncBarsDir, { recursive: true, force: true });
    fs.rmSync(fullStateDir, { recursive: true, force: true });
    fs.rmSync(truncStateDir, { recursive: true, force: true });
  }

  return { passed: allPassed, checkpointsChecked: checks.length, checks };
}

// ============================================================================
// Core 180-Day Causal Replay Loop (Mode A: Frozen | Mode B: Rolling 4H Evolution)
// ============================================================================

function createInvariantAuditor() {
  return {
    totalViolations: 0,
    violationsByRule: {
      singleTradeEquityRisk: 0,
      singleTradeMarginLoss20Pct: 0,
      leverageBounds: 0,
      liqSafetyRatio2_2x: 0,
      slotCaps_6_2_4_2: 0,
      totalOpenRisk12Pct: 0,
      cryptoBetaSameSide9Pct: 0,
      totalMargin70Pct: 0,
      maxDrawdown20Pct: 0,
      ddTierDeRisking_8_12_15_20: 0,
      stoplossStreak36hPause: 0,
      partialProfitReduction: 0,
      slMonotonicity: 0,
    },
    maxObservedPeaks: {
      maxSingleTradeRoutineRiskPct: 0,
      maxSingleTradeAPlusRiskPct: 0,
      maxSingleTradeNominalRiskPct: 0,
      maxSingleTradeMarginLossPct: 0,
      maxLeverageUsed: 0,
      minLiqSafetyRatio: null,
      maxConcurrentSlots: 0,
      maxCryptoSlots: 0,
      maxUsEquitySlots: 0,
      maxMetalsSlots: 0,
      maxTotalOpenRiskPctAtEntry: 0,
      maxCryptoBetaSameSidePctAtEntry: 0,
      maxTotalMarginPctAtEntry: 0,
      maxTotalMarginPctMarkToMarket: 0,
      maxTwrDdPct: 0,
      slStreak36hPausesTriggered: 0,
    },
    violationSamples: [],
  };
}

function recordViolation(auditor, ruleKey, detail) {
  auditor.totalViolations++;
  auditor.violationsByRule[ruleKey] = (auditor.violationsByRule[ruleKey] || 0) + 1;
  if (auditor.violationSamples.length < 25) {
    auditor.violationSamples.push({ rule: ruleKey, ...detail });
  }
}

function readActiveGenomeDisk(stateDir) {
  const p = path.join(stateDir, 'active_genome.json');
  if (!fs.existsSync(p)) return null;
  try {
    return JSON.parse(fs.readFileSync(p, 'utf8'));
  } catch {
    return null;
  }
}

function computeGenomeDelta(prevG, nextG, maxDeltas, auditorState) {
  if (!prevG || !nextG) return null;
  const num = (obj, camel, snake, fallback = undefined) => {
    const v = obj[camel] ?? obj[snake];
    return typeof v === 'number' && Number.isFinite(v) ? v : fallback;
  };
  const pairs = [
    ['minReadiness', num(prevG, 'minReadiness', 'min_readiness'), num(nextG, 'minReadiness', 'min_readiness'), MAX_ALLOWED_STEP_DELTAS.minReadiness],
    ['aplusMinReadiness', num(prevG, 'aplusMinReadiness', 'aplus_min_readiness'), num(nextG, 'aplusMinReadiness', 'aplus_min_readiness'), MAX_ALLOWED_STEP_DELTAS.aplusMinReadiness],
    ['slAtrMult1h', num(prevG, 'slAtrMult1h', 'sl_atr_mult_1h'), num(nextG, 'slAtrMult1h', 'sl_atr_mult_1h'), MAX_ALLOWED_STEP_DELTAS.slAtrMult1h],
    ['baseRiskPct', num(prevG, 'baseRiskPct', 'base_risk_pct'), num(nextG, 'baseRiskPct', 'base_risk_pct'), MAX_ALLOWED_STEP_DELTAS.baseRiskPct],
    ['aplusRiskPct', num(prevG, 'aplusRiskPct', 'aplus_risk_pct'), num(nextG, 'aplusRiskPct', 'aplus_risk_pct'), MAX_ALLOWED_STEP_DELTAS.aplusRiskPct],
    ['beTriggerR', num(prevG, 'beTriggerR', 'be_trigger_r'), num(nextG, 'beTriggerR', 'be_trigger_r'), MAX_ALLOWED_STEP_DELTAS.beTriggerR],
    ['trailAtrMult', num(prevG, 'trailAtrMult', 'trail_atr_mult'), num(nextG, 'trailAtrMult', 'trail_atr_mult'), MAX_ALLOWED_STEP_DELTAS.trailAtrMult],
    ['stallBars4h', num(prevG, 'stallBars4h', 'stall_bars_4h'), num(nextG, 'stallBars4h', 'stall_bars_4h'), MAX_ALLOWED_STEP_DELTAS.stallBars4h],
    ['invalidationR', num(prevG, 'invalidationR', 'invalidation_r'), num(nextG, 'invalidationR', 'invalidation_r'), MAX_ALLOWED_STEP_DELTAS.invalidationR],
  ];

  const diff = {};
  for (const [key, a, b, limit] of pairs) {
    if (a !== undefined && b !== undefined) {
      const d = Math.abs(b - a);
      if (d > 1e-9) diff[key] = { from: roundNum(a, 6), to: roundNum(b, 6), absDelta: roundNum(d, 6) };
      maxDeltas[key] = Math.max(maxDeltas[key] || 0, d);
      if (d > limit + 1e-6) {
        auditorState.erraticJumpViolations++;
        if (auditorState.erraticJumpSamples.length < 15) {
          auditorState.erraticJumpSamples.push({ param: key, from: a, to: b, absDelta: d, allowedMax: limit });
        }
      }
    }
  }

  const wPrev = prevG.weights;
  const wNext = nextG.weights;
  if (Array.isArray(wPrev) && Array.isArray(wNext) && wPrev.length === wNext.length) {
    let maxW = 0;
    for (let i = 0; i < wPrev.length; i++) {
      maxW = Math.max(maxW, Math.abs(Number(wNext[i]) - Number(wPrev[i])));
    }
    maxDeltas.alphaWeight = Math.max(maxDeltas.alphaWeight || 0, maxW);
    if (maxW > 1e-9) diff.maxAlphaWeightDelta = roundNum(maxW, 6);
    if (maxW > MAX_ALLOWED_STEP_DELTAS.alphaWeight + 1e-6) {
      auditorState.erraticJumpViolations++;
      if (auditorState.erraticJumpSamples.length < 15) {
        auditorState.erraticJumpSamples.push({
          param: 'alphaWeight',
          from: wPrev,
          to: wNext,
          absDelta: maxW,
          allowedMax: MAX_ALLOWED_STEP_DELTAS.alphaWeight,
        });
      }
    }
  }
  return diff;
}

async function runSingleReplayMode({
  modeName,
  enableEvolution,
  kernelBin,
  barsDir,
  floorsPath,
  dataset,
  initialEquityUsd,
  stateDir,
}) {
  const t0 = Date.now();
  return withIsolatedKernel({ kernelBin, barsDir, floorsPath, stateDir }, async ({ client }) => {
    const auditor = createInvariantAuditor();
    const openPositions = [];
    const closedTrades = [];
    let tradeSeq = 0;

    let cashEquity = initialEquityUsd;
    let peakUnitNav = 1.0;
    let dd20FlattenPaused = false;

    // 36h 2-consecutive-SL circuit breaker tracking
    let consecutiveSlStreak = 0;
    let lastSlClosedAtMs = 0;
    let slPauseUntilMs = 0;
    let pendingLossStreakEvoTrigger = false;

    // Daily TWR tracking for annualized Sharpe
    let prevDayUnitNav = 1.0;
    const dailyReturns = [];

    // Accounting & distribution counters
    let totalFeesUsd = 0;
    let totalFundingUsd = 0;
    let realFundingSettlements = 0;
    let zeroFundingPreHorizonSettlements = 0;
    let partialProfitReductionCount = 0;
    let slRatchetMovesCount = 0;

    const leverageDistribution = { '1x': 0, '2x': 0, '3x': 0, '4x': 0, '5x': 0, other: 0 };
    const setupFamilyDistribution = {};
    const sideDistribution = {
      long: { trades: 0, wins: 0, netPnlUsd: 0 },
      short: { trades: 0, wins: 0, netPnlUsd: 0 },
    };
    const groupDistribution = {
      CRYPTO: { trades: 0, netPnlUsd: 0 },
      US_EQUITY: { trades: 0, netPnlUsd: 0 },
      METALS: { trades: 0, netPnlUsd: 0 },
    };
    const totalWeeksBins = Math.ceil(dataset.oosDays / 7);
    const weeklyTradeCounts = new Array(totalWeeksBins).fill(0);

    const exitBreakdown = {
      stopLossCount: 0,
      trailingProfitStopCount: 0,
      takeProfitCount: 0,
      proactiveAdmitWrongCount: 0,
      proactiveAdmitWrongByReason: {},
      proactiveAdmitWrongSamples: [],
      otherFullCloseCount: 0,
      emergencyDdFlattenCount: 0,
      endOfWindowMarkToMarketOpenCount: 0,
    };

    let nonActionableCandidatesSeen = 0;
    let nonActionableMissingSkipReasonCount = 0;
    const vetoCodeCounts = {};
    const scanSamples = [];

    // Evolution tracking (Mode B) & anti-flat-cash readiness audit
    let activeGenomeSnapshot = readActiveGenomeDisk(stateDir) || { genomeId: 'v10_initial_default' };
    const initReadiness = Number(
      activeGenomeSnapshot?.minReadiness ?? activeGenomeSnapshot?.min_readiness ?? 56.0,
    );
    let minObservedMinReadiness = initReadiness;
    let maxObservedMinReadiness = initReadiness;
    let readinessAtOrAbove74Rounds = initReadiness >= 74.0 ? 1 : 0;

    let lastGlobalRegime = null;
    let lastRegimeShiftEvoAtMs = 0;
    const evoTracker = {
      totalRounds: 0,
      rolling4hRounds: 0,
      dailyFullRounds: 0,
      regimeShiftRounds: 0,
      challengerWinsCount: 0,
      shadowEntriesCount: 0,
      livePromotionsCount: 0,
      autoRollbacksCount: 0,
      erraticJumpViolations: 0,
      erraticJumpSamples: [],
      maxSingleStepDeltas: {},
      roundsWithFinitePbo: 0,
      roundsWithFiniteLoso: 0,
      promotedOrShadowedMissingPboOrLoso: 0,
      promotedOrShadowedViolatingPboGate: 0,
      promotedOrShadowedViolatingLosoGate: 0,
      maxPromotedCscvPbo: 0,
      minPromotedLosoReturnPct: null,
      roundSummaries: [],
    };

    const closePositionAt = async ({
      posIdx,
      fillPx,
      closedAtMs,
      exitKind,
      exitReason,
    }) => {
      const pos = openPositions[posIdx];
      const spec = SPEC_BY_ID.get(pos.instId);
      const sideSign = pos.side === 'long' ? 1 : -1;
      const exitNotionalUsd = fillPx * pos.contracts * spec.ctVal;
      const exitFeeUsd = exitNotionalUsd * TAKER_FEE_RATE;
      const grossPnlUsd = sideSign * (fillPx - pos.entryPx) * pos.contracts * spec.ctVal;
      const legCashDelta = grossPnlUsd - exitFeeUsd;
      cashEquity += legCashDelta;
      totalFeesUsd += exitFeeUsd;

      const netPnlUsd = grossPnlUsd - pos.entryFeeUsd - exitFeeUsd + pos.fundingPnlUsd;
      const realizedR = pos.initialRiskUsd > 0 ? netPnlUsd / pos.initialRiskUsd : 0;
      const holdHours = Math.max(0, (closedAtMs - pos.openedAtMs) / PERIOD_1H_MS);

      openPositions.splice(posIdx, 1);

      const tradeRecord = {
        tradeId: ++tradeSeq,
        instId: pos.instId,
        group: spec.group,
        cluster: spec.cluster,
        side: pos.side,
        setupFamily: pos.setupFamily,
        isAPlus: pos.isAPlus,
        genomeId: pos.genomeId,
        openedAtMs: pos.openedAtMs,
        openedAtIso: new Date(pos.openedAtMs).toISOString(),
        closedAtMs,
        closedAtIso: new Date(closedAtMs).toISOString(),
        holdHours: roundNum(holdHours, 2),
        contracts: pos.contracts,
        leverage: pos.leverage,
        entryPx: roundNum(pos.entryPx, 6),
        initialSlPx: roundNum(pos.initialSlPx, 6),
        finalSlPx: roundNum(pos.currentSlPx, 6),
        exitPx: roundNum(fillPx, 6),
        stopDistPct: roundNum(pos.stopDistPct * 100, 4),
        entryRiskPct: roundNum(pos.entryRiskPct * 100, 4),
        marginLossPct: roundNum(pos.marginLossPct * 100, 4),
        notionalUsd: roundNum(pos.notionalUsd, 2),
        marginUsd: roundNum(pos.marginUsd, 2),
        entryFeeUsd: roundNum(pos.entryFeeUsd, 4),
        exitFeeUsd: roundNum(exitFeeUsd, 4),
        fundingPnlUsd: roundNum(pos.fundingPnlUsd, 4),
        grossPnlUsd: roundNum(grossPnlUsd, 4),
        netPnlUsd: roundNum(netPnlUsd, 4),
        realizedR: roundNum(realizedR, 4),
        slRatchets: pos.slRatchets,
        entryReason: pos.entryReason,
        exitKind,
        exitReason,
      };
      closedTrades.push(tradeRecord);

      const weekIdx = Math.min(
        totalWeeksBins - 1,
        Math.max(0, Math.floor((pos.openedAtMs - dataset.startTsMs) / (7 * DAY_MS))),
      );
      weeklyTradeCounts[weekIdx]++;

      const sideBucket = sideDistribution[pos.side];
      sideBucket.trades++;
      if (netPnlUsd > 0) sideBucket.wins++;
      sideBucket.netPnlUsd += netPnlUsd;

      groupDistribution[spec.group].trades++;
      groupDistribution[spec.group].netPnlUsd += netPnlUsd;

      const fam = pos.setupFamily || 'UNCLASSIFIED';
      if (!setupFamilyDistribution[fam]) {
        setupFamilyDistribution[fam] = { trades: 0, wins: 0, netPnlUsd: 0 };
      }
      setupFamilyDistribution[fam].trades++;
      if (netPnlUsd > 0) setupFamilyDistribution[fam].wins++;
      setupFamilyDistribution[fam].netPnlUsd += netPnlUsd;

      // Classify exit & update 36h consecutive stop-loss streak
      const slTightenedPastEntry =
        pos.side === 'long' ? pos.currentSlPx > pos.entryPx : pos.currentSlPx < pos.entryPx;

      if (exitKind === 'STOP_LOSS') {
        if (slTightenedPastEntry || netPnlUsd > 0) {
          exitBreakdown.trailingProfitStopCount++;
          // Ratcheted trailing profit stop is NOT a losing stop-loss! Reset consecutive losing SL streak.
          consecutiveSlStreak = 0;
        } else {
          exitBreakdown.stopLossCount++;
          if (consecutiveSlStreak >= 1 && closedAtMs - lastSlClosedAtMs <= HARD_CAPS.stoplossStreakWindowMs) {
            consecutiveSlStreak++;
          } else {
            consecutiveSlStreak = 1;
          }
          lastSlClosedAtMs = closedAtMs;
          if (consecutiveSlStreak >= HARD_CAPS.stoplossStreakCount) {
            slPauseUntilMs = Math.max(slPauseUntilMs, closedAtMs + HARD_CAPS.stoplossStreakWindowMs);
            auditor.maxObservedPeaks.slStreak36hPausesTriggered++;
            pendingLossStreakEvoTrigger = true;
          }
        }
      } else if (exitKind === 'TAKE_PROFIT') {
        exitBreakdown.takeProfitCount++;
        consecutiveSlStreak = 0;
      } else if (exitKind === 'EMERGENCY_DD20_FLATTEN') {
        exitBreakdown.emergencyDdFlattenCount++;
      } else {
        const isAdmitWrong = /ADMIT_WRONG|INVALIDAT|STRUCTURE_BREAK|TIME_STALL|THESIS/i.test(exitReason || '');
        if (isAdmitWrong) {
          exitBreakdown.proactiveAdmitWrongCount++;
          const prefix = String(exitReason).split(/[:\s(]/)[0] || 'ADMIT_WRONG';
          exitBreakdown.proactiveAdmitWrongByReason[prefix] =
            (exitBreakdown.proactiveAdmitWrongByReason[prefix] || 0) + 1;
          if (exitBreakdown.proactiveAdmitWrongSamples.length < 15) {
            exitBreakdown.proactiveAdmitWrongSamples.push(tradeRecord);
          }
        } else {
          exitBreakdown.otherFullCloseCount++;
        }
        if (netPnlUsd > 0) {
          consecutiveSlStreak = 0;
        } else if (netPnlUsd < 0) {
          // Non-SL proactive cut resets consecutive hard-SL counter per Section 2.3 ("连续 2 笔止损"),
          // while still triggering regime-shift evolution if repeated losses occur.
          consecutiveSlStreak = 0;
        }
      }

      // Notify kernel online bandit/CUSUM & post-promotion shadow probation tracker causally at `closedAtMs`
      const postCloseSnap = computePortfolioSnapshot(openPositions, cashEquity, initialEquityUsd, peakUnitNav);
      await client.request({
        cmd: 'record_outcome',
        nowMs: closedAtMs,
        account: {
          totalEqUsd: postCloseSnap.totalEqUsd,
          availUsdtUsd: postCloseSnap.availUsdtUsd,
          usedMarginUsd: postCloseSnap.usedMarginUsd,
          unitNav: postCloseSnap.unitNav,
          peakUnitNav: postCloseSnap.peakUnitNav,
          twrDdPct: postCloseSnap.twrDdPct,
        },
        outcome: {
          alphaIdx: pos.dominantAlphaIdx,
          sideIsShort: pos.side === 'short',
          realizedR,
        },
      });
    };

    // ========================================================================
    // Main 1H Step-by-Step OOS Causal Loop (`4,320` steps across 180 days)
    // ========================================================================
    for (let stepIdx = 0; stepIdx < dataset.timelineCloseTs.length; stepIdx++) {
      const tClose = dataset.timelineCloseTs[stepIdx];
      const tOpen = tClose - PERIOD_1H_MS;

      // ----------------------------------------------------------------------
      // (a) STRICT INTRA-BAR STOP-LOSS FIRST RULE on `[tOpen, tClose]`
      //     Evaluated BEFORE any trailing ratchet, proactive close, or scan!
      // ----------------------------------------------------------------------
      for (let i = openPositions.length - 1; i >= 0; i--) {
        const pos = openPositions[i];
        const symData = dataset.bySymbol[pos.instIdx];
        const barIdx = symData.bar1hByOpenTs.get(tOpen);
        if (barIdx === undefined) continue;

        const o = symData.s1h.open[barIdx];
        const h = symData.s1h.high[barIdx];
        const l = symData.s1h.low[barIdx];
        const c = symData.s1h.close[barIdx];
        if (c <= 0) continue;

        const hitSl = pos.side === 'long' ? l <= pos.currentSlPx : h >= pos.currentSlPx;
        if (hitSl) {
          const rawSlPx =
            pos.side === 'long'
              ? Math.min(o, pos.currentSlPx) * (1.0 - ADVERSE_SLIPPAGE_RATE)
              : Math.max(o, pos.currentSlPx) * (1.0 + ADVERSE_SLIPPAGE_RATE);
          await closePositionAt({
            posIdx: i,
            fillPx: Math.max(symData.spec.tickSz, rawSlPx),
            closedAtMs: tClose,
            exitKind: 'STOP_LOSS',
            exitReason:
              (pos.side === 'long' ? pos.currentSlPx > pos.entryPx : pos.currentSlPx < pos.entryPx)
                ? 'TRAILING_SL_PROFIT_LOCK'
                : 'EXCHANGE_MARK_HARD_SL',
          });
          continue;
        }

        // Only if SL was NOT touched in `[tOpen, tClose]`, check optional TP
        if (pos.currentTpPx && pos.currentTpPx > 0) {
          const hitTp = pos.side === 'long' ? h >= pos.currentTpPx : l <= pos.currentTpPx;
          if (hitTp) {
            const tpFillPx =
              pos.side === 'long'
                ? Math.max(o, pos.currentTpPx)
                : Math.min(o, pos.currentTpPx);
            await closePositionAt({
              posIdx: i,
              fillPx: tpFillPx,
              closedAtMs: tClose,
              exitKind: 'TAKE_PROFIT',
              exitReason: 'EXCHANGE_TP_HIT',
            });
            continue;
          }
        }

        // Surviving position updates markPx and monotonic post-fill bestPx/worstPx at `tClose`
        pos.markPx = c;
        if (pos.side === 'long') {
          pos.bestPx = Math.max(pos.bestPx, h, c);
          pos.worstPx = Math.min(pos.worstPx, l, c);
        } else {
          pos.bestPx = Math.min(pos.bestPx, l, c);
          pos.worstPx = Math.max(pos.worstPx, h, c);
        }
      }

      // ----------------------------------------------------------------------
      // (b) 8H Historical Funding Settlements (`00:00, 08:00, 16:00 UTC`)
      // ----------------------------------------------------------------------
      if (tClose % PERIOD_8H_MS === 0 && openPositions.length > 0) {
        for (const pos of openPositions) {
          const symData = dataset.bySymbol[pos.instIdx];
          const { rate, isReal } = resolveFundingRateAt8h(symData, tClose);
          if (isReal) realFundingSettlements++;
          else zeroFundingPreHorizonSettlements++;
          if (rate !== 0) {
            const sideSign = pos.side === 'long' ? 1 : -1;
            const notionalUsd = pos.contracts * symData.spec.ctVal * pos.markPx;
            const cashflow = -sideSign * notionalUsd * rate;
            cashEquity += cashflow;
            pos.fundingPnlUsd += cashflow;
            totalFundingUsd += cashflow;
          }
        }
      }

      // ----------------------------------------------------------------------
      // Mark-to-Market Portfolio Snapshot & Section 2.3 20% MaxDD Circuit Breaker
      // ----------------------------------------------------------------------
      let snap = computePortfolioSnapshot(openPositions, cashEquity, initialEquityUsd, peakUnitNav);
      peakUnitNav = snap.peakUnitNav;
      auditor.maxObservedPeaks.maxTwrDdPct = Math.max(auditor.maxObservedPeaks.maxTwrDdPct, snap.twrDdPct);
      auditor.maxObservedPeaks.maxTotalMarginPctMarkToMarket = Math.max(
        auditor.maxObservedPeaks.maxTotalMarginPctMarkToMarket,
        snap.totalMarginPct,
      );

      if (snap.twrDdPct > HARD_CAPS.maxDrawdownHaltPct + ULP_EPS) {
        recordViolation(auditor, 'maxDrawdown20Pct', {
          tsIso: new Date(tClose).toISOString(),
          twrDdPct: roundNum(snap.twrDdPct, 4),
        });
      }

      // Section 2.3: At 20% drawdown redline, immediately flatten 100% of positions & latch pause!
      if (snap.twrDdPct >= HARD_CAPS.maxDrawdownHaltPct) {
        dd20FlattenPaused = true;
        for (let i = openPositions.length - 1; i >= 0; i--) {
          const pos = openPositions[i];
          const spec = SPEC_BY_ID.get(pos.instId);
          const exitPx =
            pos.side === 'long'
              ? Math.max(spec.tickSz, pos.markPx * (1.0 - ADVERSE_SLIPPAGE_RATE))
              : pos.markPx * (1.0 + ADVERSE_SLIPPAGE_RATE);
          await closePositionAt({
            posIdx: i,
            fillPx: exitPx,
            closedAtMs: tClose,
            exitKind: 'EMERGENCY_DD20_FLATTEN',
            exitReason: `DD_20PCT_EMERGENCY_FLATTEN (twrDdPct=${snap.twrDdPct.toFixed(2)}%)`,
          });
        }
        snap = computePortfolioSnapshot(openPositions, cashEquity, initialEquityUsd, peakUnitNav);
        peakUnitNav = snap.peakUnitNav;
      }

      // Build causal quotes at `tClose` (strictly `<= tClose`)
      const { quotes, btc1hRetPct, maxAbs1hZ } = buildCausalQuotesAt(dataset, tClose);

      // ----------------------------------------------------------------------
      // (c) High-Frequency Causal Self-Evolution (`Mode B` ONLY)
      //     Every 4H close (`00/04/08/12/16/20 UTC`), Daily Full (`00:00 UTC`),
      //     plus extra Regime-Shift / Volatility-Spike / Loss-Streak triggers.
      // ----------------------------------------------------------------------
      if (enableEvolution) {
        const is24hBoundary = tClose % DAY_MS === 0;
        const is4hBoundary = tClose % PERIOD_4H_MS === 0;
        const isVolSpike = Math.abs(btc1hRetPct) >= 3.5 || maxAbs1hZ >= 4.0;
        const canFireRegimeShift = tClose - lastRegimeShiftEvoAtMs >= PERIOD_4H_MS;

        let evoMode = null;
        let evoDays = 120;
        let evoChallengers = 32;

        if (is24hBoundary) {
          evoMode = 'daily_full';
          evoDays = 180;
          evoChallengers = 64;
        } else if (is4hBoundary) {
          evoMode = 'rolling_4h';
          evoDays = 120;
          evoChallengers = 32;
        } else if ((pendingLossStreakEvoTrigger || isVolSpike) && canFireRegimeShift) {
          evoMode = 'regime_shift';
          evoDays = 90;
          evoChallengers = 32;
          lastRegimeShiftEvoAtMs = tClose;
        }
        pendingLossStreakEvoTrigger = false;

        if (evoMode) {
          const prevGenome = activeGenomeSnapshot;
          const evoResp = await client.request({
            cmd: 'evolve',
            nowMs: tClose,
            cutoffTsMs: tClose,
            mode: evoMode,
            days: evoDays,
            challengers: evoChallengers,
            promote: true,
          });

          evoTracker.totalRounds++;
          if (evoMode === 'daily_full') evoTracker.dailyFullRounds++;
          else if (evoMode === 'rolling_4h') evoTracker.rolling4hRounds++;
          else evoTracker.regimeShiftRounds++;

          const shadowAct = String(
            evoResp?.shadowAction || evoResp?.action || evoResp?.paramRecord?.action || '',
          );
          const isShadowEntry = Boolean(
            shadowAct === 'ENTER_SHADOW' ||
              evoResp?.shadowEntered === true ||
              evoResp?.verdict === 'ENTER_SHADOW',
          );
          const isRollback = Boolean(
            shadowAct === 'AUTO_ROLLBACK' ||
              evoResp?.rolledBack === true ||
              evoResp?.verdict === 'AUTO_ROLLBACK' ||
              evoResp?.shadowStatus === 'ROLLED_BACK',
          );
          const isPromoted = Boolean(
            !isRollback &&
              (shadowAct === 'PROMOTE_SHADOW_TO_LIVE' ||
                evoResp?.promoted === true ||
                evoResp?.shadowStatus === 'PROMOTED'),
          );

          if (evoResp?.verdict === 'PROMOTE_CHALLENGER' || evoResp?.challengerWon) {
            evoTracker.challengerWinsCount++;
          }
          if (isShadowEntry) evoTracker.shadowEntriesCount++;
          if (isPromoted) evoTracker.livePromotionsCount++;
          if (isRollback) evoTracker.autoRollbacksCount++;

          // Empirically verify PBO & 24-LOSO metrics on every evolution response (never hardcode true!)
          const winPbo = evoResp?.winner?.cscvPbo ?? evoResp?.cscvPbo ?? evoResp?.incumbent?.cscvPbo;
          const winLoso =
            evoResp?.winner?.losoMinReturnPct ??
            evoResp?.losoMinReturnPct ??
            evoResp?.incumbent?.losoMinReturnPct;
          const hasFinitePbo = typeof winPbo === 'number' && Number.isFinite(winPbo);
          const hasFiniteLoso = typeof winLoso === 'number' && Number.isFinite(winLoso);
          if (hasFinitePbo) evoTracker.roundsWithFinitePbo++;
          if (hasFiniteLoso) evoTracker.roundsWithFiniteLoso++;

          if (isShadowEntry || isPromoted) {
            const evalPbo = evoResp?.winner?.cscvPbo ?? evoResp?.paramRecord?.cscvPbo ?? evoResp?.cscvPbo;
            const evalLoso =
              evoResp?.winner?.losoMinReturnPct ??
              evoResp?.paramRecord?.losoMinReturnPct ??
              evoResp?.losoMinReturnPct;
            const evalLosoPos =
              evoResp?.winner?.losoPositiveSymbols ??
              evoResp?.paramRecord?.losoPositiveSymbols ??
              24;
            const evalRejects = Array.isArray(evoResp?.winner?.rejectReasons)
              ? evoResp.winner.rejectReasons
              : [];
            if (
              typeof evalPbo !== 'number' ||
              !Number.isFinite(evalPbo) ||
              typeof evalLoso !== 'number' ||
              !Number.isFinite(evalLoso)
            ) {
              evoTracker.promotedOrShadowedMissingPboOrLoso++;
            } else {
              evoTracker.maxPromotedCscvPbo = Math.max(evoTracker.maxPromotedCscvPbo, evalPbo);
              evoTracker.minPromotedLosoReturnPct =
                evoTracker.minPromotedLosoReturnPct === null
                  ? evalLoso
                  : Math.min(evoTracker.minPromotedLosoReturnPct, evalLoso);
              if (evalPbo > 0.45 + ULP_EPS || evalRejects.some((r) => /PBO/i.test(String(r)))) {
                evoTracker.promotedOrShadowedViolatingPboGate++;
              }
              if (
                evalLosoPos < 18 ||
                evalLoso <= -3.0 - ULP_EPS ||
                evalRejects.some((r) => /LOSO/i.test(String(r))) ||
                evoResp?.winner?.passedGates === false
              ) {
                evoTracker.promotedOrShadowedViolatingLosoGate++;
              }
            }
          }

          const nextGenome =
            readActiveGenomeDisk(stateDir) ||
            (evoResp?.promoted ? evoResp?.winner?.genome : null) ||
            evoResp?.activeGenome ||
            prevGenome;

          const curReadiness = Number(
            nextGenome?.minReadiness ?? nextGenome?.min_readiness ?? initReadiness,
          );
          if (Number.isFinite(curReadiness)) {
            minObservedMinReadiness = Math.min(minObservedMinReadiness, curReadiness);
            maxObservedMinReadiness = Math.max(maxObservedMinReadiness, curReadiness);
            if (curReadiness >= 74.0 - ULP_EPS) {
              readinessAtOrAbove74Rounds++;
            }
          }

          const paramDiff = computeGenomeDelta(
            prevGenome,
            nextGenome,
            evoTracker.maxSingleStepDeltas,
            evoTracker,
          );
          activeGenomeSnapshot = nextGenome;

          if (
            evoResp?.promoted ||
            evoResp?.rolledBack ||
            evoResp?.shadowEntered ||
            evoTracker.roundSummaries.length < 12 ||
            evoMode === 'regime_shift'
          ) {
            if (evoTracker.roundSummaries.length < 80) {
              evoTracker.roundSummaries.push({
                round: evoTracker.totalRounds,
                tsMs: tClose,
                tsIso: new Date(tClose).toISOString(),
                mode: evoMode,
                verdict: evoResp?.verdict || null,
                promoted: Boolean(evoResp?.promoted),
                rolledBack: Boolean(evoResp?.rolledBack),
                activeGenomeId: nextGenome?.genomeId ?? nextGenome?.genome_id ?? null,
                incumbentRetPct: evoResp?.incumbent?.totalReturnPct ?? null,
                winnerRetPct: evoResp?.winner?.totalReturnPct ?? null,
                winnerPbo: evoResp?.winner?.cscvPbo ?? null,
                winnerLosoMinRetPct: evoResp?.winner?.losoMinReturnPct ?? null,
                paramDiff,
              });
            }
          }
        }
      }

      // ----------------------------------------------------------------------
      // (d) Causal `scan` at `nowMs = tClose`
      // ----------------------------------------------------------------------
      const isSlStreakPausedNow = tClose < slPauseUntilMs;
      const effConsecutiveSl36h = isSlStreakPausedNow
        ? Math.max(HARD_CAPS.stoplossStreakCount, consecutiveSlStreak)
        : (tClose - lastSlClosedAtMs <= HARD_CAPS.stoplossStreakWindowMs ? consecutiveSlStreak : 0);

      const buildAccountPayload = (s) => ({
        totalEqUsd: s.totalEqUsd,
        availUsdtUsd: s.availUsdtUsd,
        usedMarginUsd: s.usedMarginUsd,
        unitNav: s.unitNav,
        peakUnitNav: s.peakUnitNav,
        twrDdPct: s.twrDdPct,
        killSwitch: false,
        pauseEntries: dd20FlattenPaused || isSlStreakPausedNow,
        recentLosses36h: effConsecutiveSl36h,
        consecutiveSl36h: effConsecutiveSl36h,
        dd20FlattenPaused,
        slStreakPaused: isSlStreakPausedNow,
        inFlightOpenSymbols: [],
      });

      const buildPositionsPayload = () =>
        openPositions.map((p) => ({
          instId: p.instId,
          side: p.side,
          contracts: p.contracts,
          entryPx: p.entryPx,
          markPx: p.markPx,
          currentSlPx: p.currentSlPx,
          currentTpPx: p.currentTpPx ?? 0,
          initialRiskDistPx: p.initialRiskDistPx,
          bestPx: p.bestPx,
          worstPx: p.worstPx,
          slCoveredContracts: p.slCoveredContracts,
          slAlgoId: p.slAlgoId,
          slAlgoIds: p.slAlgoIds,
          partialHarvestDone: false,
          openedAtMs: p.openedAtMs,
          profile: p.profile,
          stallHoursLimit: p.stallHoursLimit,
          leverage: p.leverage,
          marginUsd: p.marginUsd,
          entryRiskPct: p.entryRiskPct,
          genomeId: p.genomeId,
        }));

      const scanResp = await client.request({
        cmd: 'scan',
        nowMs: tClose,
        cutoffTsMs: tClose,
        allowExtendedHoursUs: true,
        targetMarginUsd: 0,
        account: buildAccountPayload(snap),
        positions: buildPositionsPayload(),
        quotes,
        intel: { generatedAtMs: 0 },
      });

      if (!scanResp?.ok) {
        throw new Error(`Kernel scan failed at ${new Date(tClose).toISOString()}: ${scanResp?.error || 'unknown'}`);
      }

      if (enableEvolution && lastGlobalRegime && scanResp.globalRegime && scanResp.globalRegime !== lastGlobalRegime) {
        if (tClose - lastRegimeShiftEvoAtMs >= 4 * PERIOD_1H_MS && tClose % PERIOD_4H_MS !== 0) {
          pendingLossStreakEvoTrigger = true;
        }
      }
      lastGlobalRegime = scanResp.globalRegime || lastGlobalRegime;

      // Audit scan candidates: non-actionable candidates must expose concrete vetoCode/skipReason
      const cands = Array.isArray(scanResp.candidates) ? scanResp.candidates : [];
      for (const c of cands) {
        if (!c.actionable) {
          nonActionableCandidatesSeen++;
          const reasonText = String(c.skipReason || c.vetoCode || c.sizing?.blockReason || c.sizing?.blockCode || '').trim();
          if (!reasonText) {
            nonActionableMissingSkipReasonCount++;
          }
          const code = c.vetoCode || c.sizing?.blockCode || 'UNSPECIFIED_SKIP';
          vetoCodeCounts[code] = (vetoCodeCounts[code] || 0) + 1;
        }
      }
      if (stepIdx % 720 === 0 && scanSamples.length < 8) {
        scanSamples.push({
          tsIso: new Date(tClose).toISOString(),
          globalRegime: scanResp.globalRegime,
          sessionUs: scanResp.sessionUs,
          topCandidates: cands.slice(0, 4).map((c) => ({
            instId: c.instId,
            side: c.side,
            readiness: c.readiness,
            setupFamily: c.setupFamily || null,
            isAPlus: Boolean(c.isAPlus),
            actionable: c.actionable,
            vetoCode: c.vetoCode || null,
            skipReason: c.skipReason || c.sizing?.blockReason || null,
            rationale: c.rationale,
          })),
        });
      }

      // ----------------------------------------------------------------------
      // (d.1) Process Kernel `exitActions` (`FULL_CLOSE`, `MOVE_SL`, `REPAIR_SL`)
      //       Assert `0` `PARTIAL_CLOSE` actions ever occur!
      // ----------------------------------------------------------------------
      const exitActions = Array.isArray(scanResp.exitActions) ? scanResp.exitActions : [];
      for (const act of exitActions) {
        if (act.kind === 'PARTIAL_CLOSE' || (act.closeFraction !== undefined && act.closeFraction > 0 && act.closeFraction < 0.9999)) {
          partialProfitReductionCount++;
          recordViolation(auditor, 'partialProfitReduction', {
            tsIso: new Date(tClose).toISOString(),
            instId: act.instId,
            kind: act.kind,
            closeFraction: act.closeFraction,
            reason: act.reason,
          });
          continue;
        }

        const posIdx = openPositions.findIndex((p) => p.instId === act.instId);
        if (posIdx === -1) continue;
        const pos = openPositions[posIdx];
        const spec = SPEC_BY_ID.get(pos.instId);

        if (act.kind === 'FULL_CLOSE') {
          if (act.autoExecutable === false) continue;
          const exitPx =
            pos.side === 'long'
              ? Math.max(spec.tickSz, pos.markPx * (1.0 - ADVERSE_SLIPPAGE_RATE))
              : pos.markPx * (1.0 + ADVERSE_SLIPPAGE_RATE);
          await closePositionAt({
            posIdx,
            fillPx: exitPx,
            closedAtMs: tClose,
            exitKind: /DD_20PCT/i.test(act.reason || '') ? 'EMERGENCY_DD20_FLATTEN' : 'PROACTIVE_CLOSE',
            exitReason: act.reason || 'KERNEL_FULL_CLOSE',
          });
        } else if (act.kind === 'MOVE_SL' || act.kind === 'REPAIR_SL') {
          const targetSl = Number(act.targetSlPx);
          if (!Number.isFinite(targetSl) || targetSl <= 0) continue;
          const isTightening =
            pos.side === 'long' ? targetSl > pos.currentSlPx + 1e-12 : targetSl < pos.currentSlPx - 1e-12;
          const isSafeSideOfMark =
            pos.side === 'long'
              ? targetSl <= pos.markPx - spec.tickSz + 1e-9
              : targetSl >= pos.markPx + spec.tickSz - 1e-9;

          if (!isTightening && pos.currentSlPx > 0) {
            recordViolation(auditor, 'slMonotonicity', {
              tsIso: new Date(tClose).toISOString(),
              instId: pos.instId,
              side: pos.side,
              prevSlPx: pos.currentSlPx,
              attemptedSlPx: targetSl,
            });
            continue;
          }
          if (isSafeSideOfMark) {
            pos.currentSlPx = targetSl;
            pos.slRatchets++;
            slRatchetMovesCount++;
          }
        }
      }

      // Refresh portfolio snapshot after any closes/ratchets before processing new entries
      snap = computePortfolioSnapshot(openPositions, cashEquity, initialEquityUsd, peakUnitNav);
      peakUnitNav = snap.peakUnitNav;

      // ----------------------------------------------------------------------
      // (d.2) Process Actionable Entry Candidates in Rank Order via `check_order`
      // ----------------------------------------------------------------------
      const actionableCands = cands.filter((c) => c.actionable === true);
      for (const cand of actionableCands) {
        if (openPositions.length >= HARD_CAPS.maxTotalSlots) break;
        if (openPositions.some((p) => p.instId === cand.instId)) continue;

        const spec = SPEC_BY_ID.get(cand.instId);
        const q = quotes[cand.instId];
        if (!spec || !q || q.markPx <= 0) continue;

        const side = String(cand.side).toLowerCase() === 'short' ? 'short' : 'long';
        // Apply 3.0 bps adverse entry fill price relative to bar close mid BEFORE risk check
        // so kernel `check_order` sizes & verifies all caps at the exact adverse execution price!
        const adverseEntryPx =
          side === 'long'
            ? ceilToTick(q.markPx * (1.0 + ADVERSE_SLIPPAGE_RATE), spec.tickSz)
            : floorToTick(q.markPx * (1.0 - ADVERSE_SLIPPAGE_RATE), spec.tickSz);

        const rawSlPx = Number(cand.sizing?.slPx ?? 0);
        if (!Number.isFinite(rawSlPx) || rawSlPx <= 0) continue;
        if (side === 'long' && rawSlPx >= adverseEntryPx) continue;
        if (side === 'short' && rawSlPx <= adverseEntryPx) continue;

        const isAPlus = Boolean(
          cand.isAPlus ?? ((cand.sizing?.riskPct ?? 0) > HARD_CAPS.routineRiskCapPct + 1e-6),
        );

        const checkResp = await client.request({
          cmd: 'check_order',
          nowMs: tClose,
          cutoffTsMs: tClose,
          allowExtendedHoursUs: true,
          targetMarginUsd: 0,
          account: buildAccountPayload(snap),
          positions: buildPositionsPayload(),
          quotes,
          intel: { generatedAtMs: 0 },
          order: {
            action: 'OPEN',
            instId: cand.instId,
            side,
            limitPx: adverseEntryPx,
            slPx: rawSlPx,
            tpPx: cand.sizing?.tpPx ?? 0,
            riskPct: cand.sizing?.riskPct ?? 0,
            maxLever: cand.sizing?.leverage || spec.maxLever,
            profile: cand.suggestedProfile || 'RUNNER_PURE',
            isAPlus,
          },
        });

        const plan = checkResp?.orderPlan;
        if (!checkResp?.ok || !plan?.allowed || !(plan.contracts >= spec.minSz)) {
          continue;
        }

        const entryPx = plan.limitPx > 0 ? plan.limitPx : adverseEntryPx;
        const slPx = plan.slPx > 0 ? plan.slPx : rawSlPx;
        const contracts = plan.contracts;
        const leverage = plan.leverage;
        const notionalUsd = entryPx * contracts * spec.ctVal;
        const marginUsd = notionalUsd / leverage;
        const stopDistPx = Math.abs(entryPx - slPx);
        const stopDistPct = stopDistPx / entryPx;
        const entryFeeUsd = notionalUsd * TAKER_FEE_RATE;
        const estSlExitFeeUsd = slPx * contracts * spec.ctVal * TAKER_FEE_RATE;
        const nominalRiskUsd = stopDistPx * contracts * spec.ctVal;
        const feeIncludedRiskUsd = nominalRiskUsd + entryFeeUsd + estSlExitFeeUsd;

        const preEntryEq = snap.totalEqUsd;
        const preEntryDd = snap.twrDdPct;
        const nominalRiskPct = nominalRiskUsd / preEntryEq;
        const feeIncludedRiskPct = feeIncludedRiskUsd / preEntryEq;
        const marginLossPct = stopDistPct * leverage;
        const { ratio: liqSafetyRatio } = computeIndependentLiqSafety(entryPx, stopDistPx, side, leverage);

        // ====================================================================
        // INDEPENDENT ACCEPTANCE 4 PER-TRADE INVARIANT AUDIT (ZERO RELAXATION)
        // ====================================================================
        auditor.maxObservedPeaks.maxSingleTradeNominalRiskPct = Math.max(
          auditor.maxObservedPeaks.maxSingleTradeNominalRiskPct,
          nominalRiskPct,
        );
        if (isAPlus) {
          auditor.maxObservedPeaks.maxSingleTradeAPlusRiskPct = Math.max(
            auditor.maxObservedPeaks.maxSingleTradeAPlusRiskPct,
            feeIncludedRiskPct,
          );
        } else {
          auditor.maxObservedPeaks.maxSingleTradeRoutineRiskPct = Math.max(
            auditor.maxObservedPeaks.maxSingleTradeRoutineRiskPct,
            feeIncludedRiskPct,
          );
        }
        auditor.maxObservedPeaks.maxSingleTradeMarginLossPct = Math.max(
          auditor.maxObservedPeaks.maxSingleTradeMarginLossPct,
          marginLossPct,
        );
        auditor.maxObservedPeaks.maxLeverageUsed = Math.max(
          auditor.maxObservedPeaks.maxLeverageUsed,
          leverage,
        );
        auditor.maxObservedPeaks.minLiqSafetyRatio =
          auditor.maxObservedPeaks.minLiqSafetyRatio === null
            ? liqSafetyRatio
            : Math.min(auditor.maxObservedPeaks.minLiqSafetyRatio, liqSafetyRatio);

        // 1. 36h 2-consecutive-SL pause check
        if (isSlStreakPausedNow) {
          recordViolation(auditor, 'stoplossStreak36hPause', {
            tsIso: new Date(tClose).toISOString(),
            instId: cand.instId,
            slPauseUntilIso: new Date(slPauseUntilMs).toISOString(),
          });
        }

        // 2. Graded Drawdown De-Risking check (`8% / 12% / 15% / 20%`)
        let activeRiskCap = isAPlus ? HARD_CAPS.aplusRiskCapPct : HARD_CAPS.routineRiskCapPct;
        let activeLevCap = HARD_CAPS.maxLeverage;
        if (preEntryDd >= HARD_CAPS.ddTier3CloseOnlyPct || dd20FlattenPaused) {
          recordViolation(auditor, 'ddTierDeRisking_8_12_15_20', {
            tsIso: new Date(tClose).toISOString(),
            instId: cand.instId,
            reason: 'Entry admitted while DD >= 15% or dd20FlattenPaused',
            preEntryDd,
          });
          activeRiskCap = 0;
        } else if (preEntryDd >= HARD_CAPS.ddTier2Pct) {
          activeLevCap = HARD_CAPS.ddTier1MaxLeverage;
          activeRiskCap = HARD_CAPS.ddTier2RiskCapPct;
          if (!isAPlus) {
            recordViolation(auditor, 'ddTierDeRisking_8_12_15_20', {
              tsIso: new Date(tClose).toISOString(),
              instId: cand.instId,
              reason: 'Non-A+ entry admitted while 12% <= DD < 15%',
              preEntryDd,
            });
          }
        } else if (preEntryDd >= HARD_CAPS.ddTier1Pct) {
          activeRiskCap = HARD_CAPS.ddTier1RiskCapPct;
          activeLevCap = HARD_CAPS.ddTier1MaxLeverage;
        }

        // 3. Single-trade equity risk ceiling (`<= 3.0%` routine / `<= 4.5%` A+ / DD-adjusted, 0% positive overage)
        if (nominalRiskPct > activeRiskCap + ULP_EPS || feeIncludedRiskPct > activeRiskCap + ULP_EPS) {
          recordViolation(auditor, 'singleTradeEquityRisk', {
            tsIso: new Date(tClose).toISOString(),
            instId: cand.instId,
            isAPlus,
            nominalRiskPct: roundNum(nominalRiskPct * 100, 6),
            feeIncludedRiskPct: roundNum(feeIncludedRiskPct * 100, 6),
            activeCapPct: roundNum(activeRiskCap * 100, 6),
            preEntryDd: roundNum(preEntryDd, 3),
          });
        }

        // 4. Single-trade margin loss ceiling (`stopDistPct * leverage <= 20.0%`, 0% positive overage)
        if (marginLossPct > HARD_CAPS.maxSingleMarginLossPct + ULP_EPS) {
          recordViolation(auditor, 'singleTradeMarginLoss20Pct', {
            tsIso: new Date(tClose).toISOString(),
            instId: cand.instId,
            stopDistPct: roundNum(stopDistPct * 100, 6),
            leverage,
            marginLossPct: roundNum(marginLossPct * 100, 6),
          });
        }

        // 5. Leverage integer bounds (`1..=5`, `<= 3` when `DD >= 8%`)
        if (
          !Number.isInteger(leverage) ||
          leverage < HARD_CAPS.minLeverage ||
          leverage > activeLevCap
        ) {
          recordViolation(auditor, 'leverageBounds', {
            tsIso: new Date(tClose).toISOString(),
            instId: cand.instId,
            leverage,
            activeLevCap,
            preEntryDd: roundNum(preEntryDd, 3),
          });
        }

        // 6. Liquidation safety ratio (`>= 2.2x`, 0% positive overage)
        if (liqSafetyRatio + ULP_EPS < HARD_CAPS.minLiqSafetyRatio) {
          recordViolation(auditor, 'liqSafetyRatio2_2x', {
            tsIso: new Date(tClose).toISOString(),
            instId: cand.instId,
            leverage,
            liqSafetyRatio: roundNum(liqSafetyRatio, 6),
          });
        }

        // 7. Portfolio decision-time ceilings evaluated against canonical `preEntryEq` (`0%` positive overage, ULP_EPS = 1e-9)
        const admissionOpenRiskPct = (snap.openRiskUsd + feeIncludedRiskUsd) / preEntryEq;
        const admissionBetaLongPct =
          snap.cryptoBetaLongPct + (spec.isCryptoBeta && side === 'long' ? feeIncludedRiskPct : 0);
        const admissionBetaShortPct =
          snap.cryptoBetaShortPct + (spec.isCryptoBeta && side === 'short' ? feeIncludedRiskPct : 0);
        const admissionTotalMarginPct = (snap.usedMarginUsd + marginUsd) / preEntryEq;

        // Commit entry fill & pay entry taker fee (`0.05%`)
        cashEquity -= entryFeeUsd;
        totalFeesUsd += entryFeeUsd;

        const levKey = leverage >= 1 && leverage <= 5 ? `${leverage}x` : 'other';
        leverageDistribution[levKey] = (leverageDistribution[levKey] || 0) + 1;

        const genomeIdStr =
          activeGenomeSnapshot?.genomeId ??
          activeGenomeSnapshot?.genome_id ??
          'v10_initial_default';

        openPositions.push({
          instId: cand.instId,
          instIdx: spec.idx,
          side,
          contracts,
          leverage,
          entryPx,
          markPx: q.markPx,
          initialSlPx: slPx,
          currentSlPx: slPx,
          currentTpPx: plan.tpPx && plan.tpPx > 0 ? plan.tpPx : null,
          initialRiskDistPx: stopDistPx,
          initialRiskUsd: feeIncludedRiskUsd,
          stopDistPct,
          entryRiskPct: feeIncludedRiskPct,
          marginLossPct,
          notionalUsd,
          marginUsd,
          entryFeeUsd,
          fundingPnlUsd: 0,
          bestPx: side === 'long' ? Math.max(entryPx, q.markPx) : Math.min(entryPx, q.markPx),
          worstPx: side === 'long' ? Math.min(entryPx, q.markPx) : Math.max(entryPx, q.markPx),
          slCoveredContracts: contracts,
          slAlgoId: `sim_sl_${tradeSeq + openPositions.length + 1}_1`,
          slAlgoIds: [`sim_sl_${tradeSeq + openPositions.length + 1}_1`],
          openedAtMs: tClose,
          profile: cand.suggestedProfile || 'RUNNER_PURE',
          stallHoursLimit: 16.0,
          setupFamily: cand.setupFamily || 'UNCLASSIFIED',
          isAPlus,
          genomeId: genomeIdStr,
          entryReason: cand.rationale || '',
          dominantAlphaIdx: dominantAlphaIndex(cand.alphaScores),
          slRatchets: 0,
        });

        // Recompute post-admission portfolio snapshot and audit all 4 portfolio caps (`0%` positive tolerance, ULP_EPS = 1e-9)!
        snap = computePortfolioSnapshot(openPositions, cashEquity, initialEquityUsd, peakUnitNav);
        peakUnitNav = snap.peakUnitNav;

        const checkedOpenRiskPct = Math.max(admissionOpenRiskPct, snap.openRiskPct);
        const checkedBetaLongPct = Math.max(admissionBetaLongPct, snap.cryptoBetaLongPct);
        const checkedBetaShortPct = Math.max(admissionBetaShortPct, snap.cryptoBetaShortPct);
        const checkedTotalMarginPct = Math.max(admissionTotalMarginPct, snap.totalMarginPct);

        auditor.maxObservedPeaks.maxConcurrentSlots = Math.max(auditor.maxObservedPeaks.maxConcurrentSlots, snap.totalSlots);
        auditor.maxObservedPeaks.maxCryptoSlots = Math.max(auditor.maxObservedPeaks.maxCryptoSlots, snap.cryptoSlots);
        auditor.maxObservedPeaks.maxUsEquitySlots = Math.max(auditor.maxObservedPeaks.maxUsEquitySlots, snap.usEquitySlots);
        auditor.maxObservedPeaks.maxMetalsSlots = Math.max(auditor.maxObservedPeaks.maxMetalsSlots, snap.metalsSlots);
        auditor.maxObservedPeaks.maxTotalOpenRiskPctAtEntry = Math.max(
          auditor.maxObservedPeaks.maxTotalOpenRiskPctAtEntry,
          checkedOpenRiskPct,
        );
        auditor.maxObservedPeaks.maxCryptoBetaSameSidePctAtEntry = Math.max(
          auditor.maxObservedPeaks.maxCryptoBetaSameSidePctAtEntry,
          checkedBetaLongPct,
          checkedBetaShortPct,
        );
        auditor.maxObservedPeaks.maxTotalMarginPctAtEntry = Math.max(
          auditor.maxObservedPeaks.maxTotalMarginPctAtEntry,
          checkedTotalMarginPct,
        );

        if (
          snap.totalSlots > HARD_CAPS.maxTotalSlots ||
          snap.cryptoSlots > HARD_CAPS.maxCryptoSlots ||
          snap.usEquitySlots > HARD_CAPS.maxUsEquitySlots ||
          snap.metalsSlots > HARD_CAPS.maxMetalsSlots
        ) {
          recordViolation(auditor, 'slotCaps_6_2_4_2', {
            tsIso: new Date(tClose).toISOString(),
            totalSlots: snap.totalSlots,
            cryptoSlots: snap.cryptoSlots,
            usEquitySlots: snap.usEquitySlots,
            metalsSlots: snap.metalsSlots,
          });
        }
        if (checkedOpenRiskPct > HARD_CAPS.maxTotalOpenRiskPct + ULP_EPS) {
          recordViolation(auditor, 'totalOpenRisk12Pct', {
            tsIso: new Date(tClose).toISOString(),
            openRiskPct: roundNum(checkedOpenRiskPct * 100, 6),
          });
        }
        if (
          checkedBetaLongPct > HARD_CAPS.maxCryptoBetaSameSidePct + ULP_EPS ||
          checkedBetaShortPct > HARD_CAPS.maxCryptoBetaSameSidePct + ULP_EPS
        ) {
          recordViolation(auditor, 'cryptoBetaSameSide9Pct', {
            tsIso: new Date(tClose).toISOString(),
            cryptoBetaLongPct: roundNum(checkedBetaLongPct * 100, 6),
            cryptoBetaShortPct: roundNum(checkedBetaShortPct * 100, 6),
          });
        }
        if (checkedTotalMarginPct > HARD_CAPS.maxTotalMarginPct + ULP_EPS) {
          recordViolation(auditor, 'totalMargin70Pct', {
            tsIso: new Date(tClose).toISOString(),
            totalMarginPct: roundNum(checkedTotalMarginPct * 100, 6),
          });
        }
      }

      // Daily (`00:00 UTC`) unitized TWR return sampling
      if (tClose % DAY_MS === 0) {
        const daySnap = computePortfolioSnapshot(openPositions, cashEquity, initialEquityUsd, peakUnitNav);
        peakUnitNav = daySnap.peakUnitNav;
        if (prevDayUnitNav > 0) {
          dailyReturns.push(daySnap.unitNav / prevDayUnitNav - 1.0);
        }
        prevDayUnitNav = daySnap.unitNav;
      }
    }

    // Final mark-to-market accounting at `endTsMs`
    const finalSnap = computePortfolioSnapshot(openPositions, cashEquity, initialEquityUsd, peakUnitNav);
    exitBreakdown.endOfWindowMarkToMarketOpenCount = openPositions.length;

    const totalTrades = closedTrades.length;
    let wins = 0;
    let losses = 0;
    let grossProfitUsd = 0;
    let grossLossUsd = 0;
    let sumR = 0;
    for (const tr of closedTrades) {
      sumR += tr.realizedR;
      if (tr.netPnlUsd > 0) {
        wins++;
        grossProfitUsd += tr.netPnlUsd;
      } else if (tr.netPnlUsd < 0) {
        losses++;
        grossLossUsd += -tr.netPnlUsd;
      }
    }

    const profitFactor = grossLossUsd > 1e-9 ? grossProfitUsd / grossLossUsd : (grossProfitUsd > 0 ? 999.0 : 0.0);
    const winRatePct = totalTrades > 0 ? (wins / totalTrades) * 100.0 : 0.0;
    const avgR = totalTrades > 0 ? sumR / totalTrades : 0.0;
    const weeks = dataset.oosDays / 7.0;
    const avgTradesPerWeek = weeks > 0 ? totalTrades / weeks : 0.0;
    const netPnlUsd = finalSnap.totalEqUsd - initialEquityUsd;
    const netReturnPct = (netPnlUsd / initialEquityUsd) * 100.0;

    // Annualized Sharpe from daily TWR returns
    let sharpeAnnualized = 0;
    if (dailyReturns.length >= 5) {
      const mean = dailyReturns.reduce((a, b) => a + b, 0) / dailyReturns.length;
      const variance =
        dailyReturns.reduce((acc, r) => acc + (r - mean) ** 2, 0) / (dailyReturns.length - 1);
      const std = Math.sqrt(variance);
      if (std > 1e-12) {
        sharpeAnnualized = (mean / std) * Math.sqrt(365);
      }
    }

    // Read persisted `param_history.jsonl` and empirically verify PBO & 24-LOSO records on disk
    let paramHistoryRecordsCount = 0;
    let paramHistoryWithPboCount = 0;
    let paramHistoryWithLosoCount = 0;
    const paramHistorySample = [];
    const paramHistPath = path.join(stateDir, 'param_history.jsonl');
    if (fs.existsSync(paramHistPath)) {
      const lines = fs
        .readFileSync(paramHistPath, 'utf8')
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean);
      paramHistoryRecordsCount = lines.length;
      for (let i = 0; i < lines.length; i++) {
        try {
          const parsed = JSON.parse(lines[i]);
          const recPbo =
            parsed.cscvPbo ?? parsed.cscv_pbo ?? parsed.pbo ?? parsed.afterMetrics?.cscvPbo ?? parsed.winner?.cscvPbo;
          const recLoso =
            parsed.losoMinReturnPct ??
            parsed.loso_min_return_pct ??
            parsed.loso ??
            parsed.losoPassed ??
            parsed.afterMetrics?.losoMinReturnPct ??
            parsed.winner?.losoMinReturnPct;
          if (recPbo !== undefined && recPbo !== null) paramHistoryWithPboCount++;
          if (recLoso !== undefined && recLoso !== null) paramHistoryWithLosoCount++;
          if (i < 8 || i >= Math.max(8, lines.length - 5)) {
            paramHistorySample.push(parsed);
          }
        } catch {
          // ignore malformed line
        }
      }
    }

    let finalShadowState = null;
    const shadowPath = path.join(stateDir, 'shadow_state.json');
    if (fs.existsSync(shadowPath)) {
      try {
        finalShadowState = JSON.parse(fs.readFileSync(shadowPath, 'utf8'));
      } catch {
        finalShadowState = null;
      }
    }

    // Anti-flat-cash & multi-archetype diagnostics
    const activeTradingWeeksCount = weeklyTradeCounts.filter((n) => n > 0).length;
    const activeWeeksRatio =
      weeklyTradeCounts.length > 0 ? activeTradingWeeksCount / weeklyTradeCounts.length : 0;
    let maxConsecutiveZeroTradeWeeks = 0;
    let curZeroWeeks = 0;
    for (const wkTrades of weeklyTradeCounts) {
      if (wkTrades === 0) {
        curZeroWeeks++;
        maxConsecutiveZeroTradeWeeks = Math.max(maxConsecutiveZeroTradeWeeks, curZeroWeeks);
      } else {
        curZeroWeeks = 0;
      }
    }
    const distinctCoreArchetypesTraded = ['BREAKOUT', 'CONTINUATION', 'REVERSAL'].filter(
      (k) => (setupFamilyDistribution[k]?.trades || 0) > 0,
    );

    const empiricalPboGateActive =
      evoTracker.totalRounds > 0 &&
      evoTracker.roundsWithFinitePbo === evoTracker.totalRounds &&
      evoTracker.promotedOrShadowedMissingPboOrLoso === 0 &&
      evoTracker.promotedOrShadowedViolatingPboGate === 0 &&
      (paramHistoryRecordsCount === 0 || paramHistoryWithPboCount > 0);
    const empiricalLosoGateActive =
      evoTracker.totalRounds > 0 &&
      evoTracker.roundsWithFiniteLoso === evoTracker.totalRounds &&
      evoTracker.promotedOrShadowedMissingPboOrLoso === 0 &&
      evoTracker.promotedOrShadowedViolatingLosoGate === 0 &&
      (paramHistoryRecordsCount === 0 || paramHistoryWithLosoCount > 0);

    const sub5xTrades =
      leverageDistribution['1x'] +
      leverageDistribution['2x'] +
      leverageDistribution['3x'] +
      leverageDistribution['4x'];
    const has5x = leverageDistribution['5x'] > 0;
    const hasSub5x = sub5xTrades > 0;

    // Clean rounding on distributions
    for (const k of Object.keys(sideDistribution)) {
      sideDistribution[k].netPnlUsd = roundNum(sideDistribution[k].netPnlUsd, 2);
    }
    for (const k of Object.keys(groupDistribution)) {
      groupDistribution[k].netPnlUsd = roundNum(groupDistribution[k].netPnlUsd, 2);
    }
    for (const k of Object.keys(setupFamilyDistribution)) {
      setupFamilyDistribution[k].netPnlUsd = roundNum(setupFamilyDistribution[k].netPnlUsd, 2);
    }

    return {
      mode: modeName,
      enableEvolution,
      elapsedMs: Date.now() - t0,
      initialEquityUsd,
      finalEquityUsd: roundNum(finalSnap.totalEqUsd, 4),
      netPnlUsd: roundNum(netPnlUsd, 4),
      netReturnPct: roundNum(netReturnPct, 4),
      finalUnitNav: roundNum(finalSnap.unitNav, 6),
      peakUnitNav: roundNum(finalSnap.peakUnitNav, 6),
      maxTwrDdPct: roundNum(auditor.maxObservedPeaks.maxTwrDdPct, 4),
      totalTrades,
      wins,
      losses,
      winRatePct: roundNum(winRatePct, 2),
      avgTradesPerWeek: roundNum(avgTradesPerWeek, 3),
      weeklyTradeCounts,
      activeTradingWeeksCount,
      activeWeeksRatio: roundNum(activeWeeksRatio, 4),
      maxConsecutiveZeroTradeWeeks,
      minObservedMinReadiness: roundNum(minObservedMinReadiness, 4),
      maxObservedMinReadiness: roundNum(maxObservedMinReadiness, 4),
      readinessAtOrAbove74Rounds,
      distinctCoreArchetypesTraded,
      grossProfitUsd: roundNum(grossProfitUsd, 4),
      grossLossUsd: roundNum(grossLossUsd, 4),
      profitFactor: roundNum(profitFactor, 4),
      avgR: roundNum(avgR, 4),
      sharpeAnnualized: roundNum(sharpeAnnualized, 4),
      totalFeesUsd: roundNum(totalFeesUsd, 4),
      totalFundingUsd: roundNum(totalFundingUsd, 4),
      realFundingSettlements,
      zeroFundingPreHorizonSettlements,
      leverageDistribution: {
        ...leverageDistribution,
        has5x,
        hasSub5x,
      },
      setupFamilyDistribution,
      sideDistribution,
      groupDistribution,
      exitBreakdown,
      admitWrongCount: exitBreakdown.proactiveAdmitWrongCount,
      proactiveAdmitWrongCount: exitBreakdown.proactiveAdmitWrongCount,
      admitWrongExits: exitBreakdown.proactiveAdmitWrongSamples,
      partialProfitReductionCount,
      slRatchetMovesCount,
      scanAudit: {
        nonActionableCandidatesSeen,
        nonActionableMissingSkipReasonCount,
        vetoCodeCounts,
        scanSamples,
      },
      evolutionSummary: enableEvolution
        ? {
            ...evoTracker,
            erraticJumpCount: evoTracker.erraticJumpViolations,
            stepBoundsViolations: evoTracker.erraticJumpViolations,
            boundedStepsVerified: evoTracker.erraticJumpViolations === 0,
            pboGateActive: empiricalPboGateActive,
            losoGateActive: empiricalLosoGateActive,
            paramHistoryWithPboCount,
            paramHistoryWithLosoCount,
            minObservedMinReadiness: roundNum(minObservedMinReadiness, 4),
            maxObservedMinReadiness: roundNum(maxObservedMinReadiness, 4),
            readinessAtOrAbove74Rounds,
            paramHistoryRecords: paramHistoryRecordsCount,
            paramHistoryRecordsCount,
            paramHistorySample,
            finalShadowState,
            finalActiveGenome: readActiveGenomeDisk(stateDir) || activeGenomeSnapshot,
          }
        : null,
      riskAudit: {
        totalViolations: auditor.totalViolations,
        violationsByRule: auditor.violationsByRule,
      },
      invariantAudit: {
        totalViolations: auditor.totalViolations,
        violationsByRule: auditor.violationsByRule,
        maxObservedPeaks: {
          maxSingleTradeRoutineRiskPct: roundNum(auditor.maxObservedPeaks.maxSingleTradeRoutineRiskPct * 100, 4),
          maxSingleTradeAPlusRiskPct: roundNum(auditor.maxObservedPeaks.maxSingleTradeAPlusRiskPct * 100, 4),
          maxSingleTradeNominalRiskPct: roundNum(auditor.maxObservedPeaks.maxSingleTradeNominalRiskPct * 100, 4),
          maxSingleTradeMarginLossPct: roundNum(auditor.maxObservedPeaks.maxSingleTradeMarginLossPct * 100, 4),
          maxLeverageUsed: auditor.maxObservedPeaks.maxLeverageUsed,
          minLiqSafetyRatio:
            auditor.maxObservedPeaks.minLiqSafetyRatio === null
              ? null
              : roundNum(auditor.maxObservedPeaks.minLiqSafetyRatio, 4),
          maxConcurrentSlots: auditor.maxObservedPeaks.maxConcurrentSlots,
          maxCryptoSlots: auditor.maxObservedPeaks.maxCryptoSlots,
          maxUsEquitySlots: auditor.maxObservedPeaks.maxUsEquitySlots,
          maxMetalsSlots: auditor.maxObservedPeaks.maxMetalsSlots,
          maxTotalOpenRiskPctAtEntry: roundNum(auditor.maxObservedPeaks.maxTotalOpenRiskPctAtEntry * 100, 4),
          maxCryptoBetaSameSidePctAtEntry: roundNum(auditor.maxObservedPeaks.maxCryptoBetaSameSidePctAtEntry * 100, 4),
          maxTotalMarginPctAtEntry: roundNum(auditor.maxObservedPeaks.maxTotalMarginPctAtEntry * 100, 4),
          maxTotalMarginPctMarkToMarket: roundNum(auditor.maxObservedPeaks.maxTotalMarginPctMarkToMarket * 100, 4),
          maxTwrDdPct: roundNum(auditor.maxObservedPeaks.maxTwrDdPct, 4),
          slStreak36hPausesTriggered: auditor.maxObservedPeaks.slStreak36hPausesTriggered,
        },
        violationSamples: auditor.violationSamples,
      },
      openPositionsAtEnd: openPositions.map((p) => ({
        instId: p.instId,
        side: p.side,
        contracts: p.contracts,
        leverage: p.leverage,
        entryPx: roundNum(p.entryPx, 6),
        markPx: roundNum(p.markPx, 6),
        currentSlPx: roundNum(p.currentSlPx, 6),
        openedAtIso: new Date(p.openedAtMs).toISOString(),
      })),
      trades: closedTrades,
    };
  });
}

// ============================================================================
// Top-Level Orchestrator & Acceptance 1–4 Evaluator
// ============================================================================

export async function runV10AcceptanceBacktest(opts = {}) {
  const rootDir = path.resolve(opts.rootDir || process.cwd());
  const { barsDir, candlesDir, manifest } = resolveHistory(rootDir, opts);
  const floorsPath = path.resolve(rootDir, opts.floorsPath || 'scripts/immutable_floors.mjs');
  const outPath = opts.outPath === null ? null : path.resolve(rootDir, opts.outPath || 'state/v9/backtest_v10_report.json');
  const oosDays = Number(opts.days || 180);
  const initialEquityUsd = Number(opts.initialEquityUsd || 1000.0);
  const runMode = String(opts.mode || 'both').toLowerCase();
  const skipCausalityProof = Boolean(opts.skipCausalityProof);

  const defaultBin = path.resolve(rootDir, 'bin/v9-kernel');
  const cargoReleaseBin = path.resolve(rootDir, 'rust-core/target/release/v9-kernel');
  const kernelBin = opts.kernelBin
    ? path.resolve(rootDir, opts.kernelBin)
    : (fs.existsSync(defaultBin) ? defaultBin : cargoReleaseBin);

  if (!fs.existsSync(kernelBin)) {
    throw new Error(`v9-kernel binary not found at ${kernelBin}`);
  }

  // Verify immutable_floors.mjs cryptographic SHA-256 pin before running anything
  const floorsCheck = verifyImmutableFloorsIntegrity(undefined, {
    rootDir,
    expectedSha256: HARD_CAPS.expectedFloorsSha256,
    throwOnFail: true,
  });
  const actualFloorsSha = getImmutableFloorsSha256(floorsPath);
  if (actualFloorsSha !== HARD_CAPS.expectedFloorsSha256) {
    throw new Error(`FLOORS_HASH_MISMATCH: ${actualFloorsSha} !== ${HARD_CAPS.expectedFloorsSha256}`);
  }

  const dataset = loadHistoricalDataset(barsDir, candlesDir, oosDays);
  if (manifest && Date.parse(manifest.endIso) !== dataset.endTsMs) {
    throw new Error(`Replay end differs from the prepared history manifest. ${historyHint}`);
  }
  const baseTempDir = path.join(os.tmpdir(), `v10_bt_${process.pid}_${Date.now()}`);
  fs.mkdirSync(baseTempDir, { recursive: true });

  try {
    const causalityProof = skipCausalityProof
      ? { passed: null, skipped: true, checks: [] }
      : await runPhysicalCausalityProof({
          kernelBin,
          barsDir,
          floorsPath,
          dataset,
          baseTempDir,
        });

    let frozenResult = null;
    let rollingResult = null;

    if (runMode === 'both' || runMode === 'frozen') {
      frozenResult = await runSingleReplayMode({
        modeName: 'frozen_initial',
        enableEvolution: false,
        kernelBin,
        barsDir,
        floorsPath,
        dataset,
        initialEquityUsd,
        stateDir: path.join(baseTempDir, 'mode_a_frozen'),
      });
    }

    if (runMode === 'both' || runMode === 'rolling') {
      rollingResult = await runSingleReplayMode({
        modeName: 'rolling_4h_evolution',
        enableEvolution: true,
        kernelBin,
        barsDir,
        floorsPath,
        dataset,
        initialEquityUsd,
        stateDir: path.join(baseTempDir, 'mode_b_rolling'),
      });
    }

    const primary = rollingResult || frozenResult;

    const acc1 = {
      oosDaysExact180: oosDays === 180,
      netReturnPct: primary.netReturnPct,
      targetNetReturnGt20Pct: primary.netReturnPct > 20.0,
      maxTwrDdPct: primary.maxTwrDdPct,
      targetMaxDdLe20Pct: primary.maxTwrDdPct <= 20.0,
      profitFactor: primary.profitFactor,
      targetProfitFactorGe1_3: primary.profitFactor >= 1.3,
    };
    acc1.passed =
      acc1.oosDaysExact180 &&
      acc1.targetNetReturnGt20Pct &&
      acc1.targetMaxDdLe20Pct &&
      acc1.targetProfitFactorGe1_3;

    const acc2 = {
      avgTradesPerWeek: primary.avgTradesPerWeek,
      targetAvgTradesPerWeekGe5: primary.avgTradesPerWeek >= 5.0,
      activeTradingWeeksCount: primary.activeTradingWeeksCount,
      totalWeeksBins: primary.weeklyTradeCounts.length,
      maxConsecutiveZeroTradeWeeks: primary.maxConsecutiveZeroTradeWeeks,
      notDegeneratedIntoLongFlatCash:
        primary.readinessAtOrAbove74Rounds === 0 &&
        primary.maxObservedMinReadiness < 74.0 &&
        primary.activeWeeksRatio >= 0.70 &&
        primary.maxConsecutiveZeroTradeWeeks <= 3,
      maxObservedMinReadiness: primary.maxObservedMinReadiness,
      readinessAtOrAbove74Rounds: primary.readinessAtOrAbove74Rounds,
      setupFamilyDistribution: primary.setupFamilyDistribution,
      distinctCoreArchetypesTraded: primary.distinctCoreArchetypesTraded,
      multiArchetypeParticipation: primary.distinctCoreArchetypesTraded.length >= 2,
      leverageDistribution: primary.leverageDistribution,
      coversBoth5xAndSub5x: Boolean(
        primary.leverageDistribution.has5x && primary.leverageDistribution.hasSub5x,
      ),
      partialProfitReductionCount: primary.partialProfitReductionCount,
      zeroPartialProfitReductions: primary.partialProfitReductionCount === 0,
      proactiveAdmitWrongCount: primary.exitBreakdown.proactiveAdmitWrongCount,
      hasProactiveAdmitWrongExits: primary.exitBreakdown.proactiveAdmitWrongCount > 0,
      nonActionableMissingSkipReasonCount: primary.scanAudit.nonActionableMissingSkipReasonCount,
      everyScanOutputsReasons: primary.scanAudit.nonActionableMissingSkipReasonCount === 0,
    };
    acc2.passed =
      acc2.targetAvgTradesPerWeekGe5 &&
      acc2.notDegeneratedIntoLongFlatCash &&
      acc2.multiArchetypeParticipation &&
      acc2.coversBoth5xAndSub5x &&
      acc2.zeroPartialProfitReductions &&
      acc2.hasProactiveAdmitWrongExits &&
      acc2.everyScanOutputsReasons;

    const acc3 =
      frozenResult && rollingResult
        ? {
            rollingNetReturnPct: rollingResult.netReturnPct,
            frozenNetReturnPct: frozenResult.netReturnPct,
            rollingProfitFactor: rollingResult.profitFactor,
            frozenProfitFactor: frozenResult.profitFactor,
            rollingMaxDdPct: rollingResult.maxTwrDdPct,
            frozenMaxDdPct: frozenResult.maxTwrDdPct,
            rollingNotWorseThanFrozen: rollingResult.netReturnPct >= frozenResult.netReturnPct - ULP_EPS,
            totalEvolutionRounds: rollingResult.evolutionSummary.totalRounds,
            rolling4hRounds: rollingResult.evolutionSummary.rolling4hRounds,
            dailyFullRounds: rollingResult.evolutionSummary.dailyFullRounds,
            regimeShiftRounds: rollingResult.evolutionSummary.regimeShiftRounds,
            shadowEntriesCount: rollingResult.evolutionSummary.shadowEntriesCount,
            livePromotionsCount: rollingResult.evolutionSummary.livePromotionsCount,
            autoRollbacksCount: rollingResult.evolutionSummary.autoRollbacksCount,
            erraticJumpViolations: rollingResult.evolutionSummary.erraticJumpViolations,
            noErraticParameterJumps: rollingResult.evolutionSummary.erraticJumpViolations === 0,
            pboGateActive: rollingResult.evolutionSummary.pboGateActive,
            losoGateActive: rollingResult.evolutionSummary.losoGateActive,
            maxSingleStepDeltas: rollingResult.evolutionSummary.maxSingleStepDeltas,
            paramHistoryRecordsCount: rollingResult.evolutionSummary.paramHistoryRecordsCount,
            traceableHistoryPersisted: rollingResult.evolutionSummary.paramHistoryRecordsCount > 0,
          }
        : {
            passed: false,
            reason: 'Both frozen and rolling modes must be executed for Acceptance 3 comparison.',
          };
    if (frozenResult && rollingResult) {
      acc3.passed =
        acc3.rollingNotWorseThanFrozen &&
        acc3.totalEvolutionRounds >= 1000 &&
        acc3.noErraticParameterJumps &&
        acc3.pboGateActive &&
        acc3.losoGateActive &&
        acc3.traceableHistoryPersisted;
    }

    const frozenViolations = frozenResult ? frozenResult.invariantAudit.totalViolations : 0;
    const rollingViolations = rollingResult ? rollingResult.invariantAudit.totalViolations : 0;
    const acc4 = {
      frozenViolations,
      rollingViolations,
      totalViolationsAcrossAllRuns: frozenViolations + rollingViolations,
      causalityZeroLookaheadPassed: causalityProof.skipped ? null : causalityProof.passed,
      passed:
        frozenViolations === 0 &&
        rollingViolations === 0 &&
        (causalityProof.skipped || causalityProof.passed === true),
    };

    const oosWindowMeta = {
      startTsMs: dataset.startTsMs,
      endTsMs: dataset.endTsMs,
      startIso: new Date(dataset.startTsMs).toISOString(),
      endIso: new Date(dataset.endTsMs).toISOString(),
      days: dataset.oosDays,
      weeks: roundNum(dataset.oosDays / 7.0, 4),
      total1hSteps: dataset.timelineCloseTs.length,
      total4hBoundaries: dataset.timelineCloseTs.filter((t) => t % PERIOD_4H_MS === 0).length,
      total8hFundingTicks: dataset.timelineCloseTs.filter((t) => t % PERIOD_8H_MS === 0).length,
    };

    const combinedRiskAudit = {
      totalViolations: frozenViolations + rollingViolations,
      frozenViolations,
      rollingViolations,
      rollingViolationsByRule: rollingResult?.invariantAudit?.violationsByRule || null,
      frozenViolationsByRule: frozenResult?.invariantAudit?.violationsByRule || null,
    };

    const report = {
      schemaVersion: 'v10.0',
      generatedAt: new Date().toISOString(),
      kernelBinaryPath: path.relative(rootDir, kernelBin) || kernelBin,
      kernelBinarySha256: sha256File(kernelBin),
      immutableFloorsSha256: floorsCheck.actualSha256,
      oosWindow: oosWindowMeta,
      dataset: {
        source: manifest ? 'prepared' : 'local',
        filesSha256: manifest?.files,
        barsDir: path.relative(rootDir, barsDir) || 'data/v9/bars',
        candlesDir: path.relative(rootDir, candlesDir) || 'data/candles',
        format: V9BARS_MAGIC,
        symbolCount: ACTIVE_SWAPS.length,
        oosWindow: oosWindowMeta,
        symbols: dataset.symbolCoverage,
      },
      assumptions: {
        initialEquityUsd,
        scaleAgnosticUnitizedTwr: true,
        takerFeeRatePerSide: TAKER_FEE_RATE,
        takerFeePct: TAKER_FEE_RATE * 100,
        roundTripTakerFeePct: TAKER_FEE_RATE * 2 * 100,
        adverseSlippageBps: ADVERSE_SLIPPAGE_BPS,
        adverseEntrySlippageBps: ADVERSE_SLIPPAGE_BPS,
        adverseStopSlippageBps: ADVERSE_SLIPPAGE_BPS,
        adverseMarketExitSlippageBps: ADVERSE_SLIPPAGE_BPS,
        l2TopBookSpreadBps: L2_TOP_BOOK_SPREAD_BPS,
        fundingIncluded: true,
        missingFundingPolicy: 'Use an embedded rate if present, otherwise zero.',
        slStreakReview: 'Backtest assumes approval after 36h. The gateway requires manual confirmation.',
        intrabarSlFirst: true,
        intraBarOrderOfOperations:
          '1) Intra-bar HARD SL check FIRST (`low <= currentSlPx` for Long at `min(open, sl)*(1-3bps)`, `high >= currentSlPx` for Short at `max(open, sl)*(1+3bps)`); 2) 8H funding cashflows (`00/08/16 UTC`); 3) 20% MaxDD circuit breaker check; 4) Causal 4H/24H/Regime-Shift `evolve` at `cutoffTsMs=t`; 5) Causal `scan` -> `exitActions` (`FULL_CLOSE`, monotonic `MOVE_SL`, assert `0` `PARTIAL_CLOSE`) -> `check_order` entries at `adverseEntryPx`.',
        fundingScheduleUtc: ['00:00', '08:00', '16:00'],
        fundingCashflowFormula: '-sideSign * notionalUsd * historicalFundingRate',
      },
      causalityProof,
      acceptanceChecks: {
        allPassed: Boolean(acc1.passed && acc2.passed && acc3.passed && acc4.passed),
        acceptance1_oosPerformance: acc1,
        acceptance2_frequencyAndBehavior: acc2,
        acceptance3_rollingSelfEvolution: acc3,
        acceptance4_zeroRiskViolations: acc4,
      },
      totalRiskViolations: combinedRiskAudit.totalViolations,
      riskAudit: combinedRiskAudit,
      invariantAudit: combinedRiskAudit,
      evolutionSummary: rollingResult?.evolutionSummary
        ? {
            ...rollingResult.evolutionSummary,
            rollingNotWorseThanFrozen: acc3.rollingNotWorseThanFrozen ?? null,
          }
        : null,
      frozenInitial: frozenResult,
      rollingEvolution: rollingResult,
      modes: {
        frozen: frozenResult,
        rolling: rollingResult,
        rollingEvolution: rollingResult,
      },
    };

    if (outPath) {
      fs.mkdirSync(path.dirname(outPath), { recursive: true });
      const tmpOut = `${outPath}.tmp.${process.pid}`;
      fs.writeFileSync(tmpOut, `${JSON.stringify(report, null, 2)}\n`, 'utf8');
      fs.renameSync(tmpOut, outPath);
    }

    return report;
  } finally {
    fs.rmSync(baseTempDir, { recursive: true, force: true });
  }
}

function formatSummaryConsole(report) {
  const lines = [];
  const win = report.dataset.oosWindow;
  lines.push(`=== AETHER-V10 INDEPENDENT 180-DAY CAUSAL OOS BACKTEST ===`);
  lines.push(`Window: ${win.startIso} -> ${win.endIso} (${win.days}d | ${win.total1hSteps}x1H | ${win.total4hBoundaries}x4H | 24 Swaps)`);
  lines.push(`History: ${report.dataset.barsDir}. ${report.assumptions.missingFundingPolicy}`);
  lines.push(report.assumptions.slStreakReview);
  lines.push(`Frictions: Fee=${(TAKER_FEE_RATE * 100).toFixed(2)}%/side (${(TAKER_FEE_RATE * 200).toFixed(2)}% RT) | Slippage=${ADVERSE_SLIPPAGE_BPS}bps (entry/SL/close) | Spread=${L2_TOP_BOOK_SPREAD_BPS}bps | 8H Funding | SL-First`);
  lines.push(`Causality File-Truncation Zero-Lookahead Proof: ${report.causalityProof.skipped ? 'SKIPPED' : (report.causalityProof.passed ? 'PASS (0 future bits)' : 'FAIL')}`);

  for (const [label, res] of [
    ['Mode A (Frozen Initial)', report.modes.frozen],
    ['Mode B (4H Rolling Evo)', report.modes.rollingEvolution],
  ]) {
    if (!res) continue;
    const ld = res.leverageDistribution;
    lines.push(
      `--- ${label} (${(res.elapsedMs / 1000).toFixed(2)}s) ---\n` +
        `  NetReturn=${res.netReturnPct >= 0 ? '+' : ''}${res.netReturnPct.toFixed(2)}% | MaxDD=${res.maxTwrDdPct.toFixed(2)}% | PF=${res.profitFactor.toFixed(3)} | Sharpe=${res.sharpeAnnualized.toFixed(2)}\n` +
        `  Trades=${res.totalTrades} (${res.avgTradesPerWeek.toFixed(2)}/wk across ${res.activeTradingWeeksCount}/${res.weeklyTradeCounts.length} wks) | WR=${res.winRatePct.toFixed(1)}% | AvgR=${res.avgR.toFixed(3)}\n` +
        `  Leverage: 1x=${ld['1x']} 2x=${ld['2x']} 3x=${ld['3x']} 4x=${ld['4x']} 5x=${ld['5x']} | PartialReduces=${res.partialProfitReductionCount} | AdmitWrong=${res.exitBreakdown.proactiveAdmitWrongCount}\n` +
        `  Fees=$${res.totalFeesUsd.toFixed(2)} | Funding=$${res.totalFundingUsd.toFixed(2)} (real8H=${res.realFundingSettlements}) | RiskViolations=${res.invariantAudit.totalViolations}`,
    );
    if (res.evolutionSummary) {
      const es = res.evolutionSummary;
      lines.push(
        `  Evolution: Rounds=${es.totalRounds} (4H=${es.rolling4hRounds}, 24H=${es.dailyFullRounds}, RegimeShift=${es.regimeShiftRounds}) | ChalWins=${es.challengerWinsCount} | Shadow=${es.shadowEntriesCount} | Promoted=${es.livePromotionsCount} | Rollbacks=${es.autoRollbacksCount} | ErraticJumps=${es.erraticJumpViolations} | ParamHistLines=${es.paramHistoryRecordsCount}`,
      );
    }
  }

  const ac = report.acceptanceChecks;
  lines.push(
    `=== ACCEPTANCE VERDICTS ===\n` +
      `  [4.1] 180d OOS Performance (Ret>+20%, DD<=20%, PF>=1.3): ${ac.acceptance1_oosPerformance.passed ? 'PASS' : 'FAIL'}\n` +
      `  [4.2] Frequency & Behavior (>=5/wk, 5x+<5x, 0 partial, admit-wrong, skipReasons): ${ac.acceptance2_frequencyAndBehavior.passed ? 'PASS' : 'FAIL'}\n` +
      `  [4.3] 4H Rolling Self-Evolution (Rolling>=Frozen, bounded deltas, traceable): ${ac.acceptance3_rollingSelfEvolution.passed ? 'PASS' : 'FAIL'}\n` +
      `  [4.4] Zero Risk Ceiling Violations & Zero Lookahead: ${ac.acceptance4_zeroRiskViolations.passed ? 'PASS' : 'FAIL'}`,
  );
  return lines.join('\n');
}

async function cliMain() {
  const { values } = parseArgs({
    options: {
      'kernel-bin': { type: 'string' },
      'bars-dir': { type: 'string' },
      'candles-dir': { type: 'string' },
      'floors-path': { type: 'string' },
      out: { type: 'string' },
      'no-write': { type: 'boolean', default: false },
      days: { type: 'string' },
      'initial-equity': { type: 'string' },
      mode: { type: 'string' },
      'skip-causality-proof': { type: 'boolean', default: false },
      json: { type: 'boolean', default: false },
    },
    allowPositionals: false,
  });

  const report = await runV10AcceptanceBacktest({
    kernelBin: values['kernel-bin'],
    barsDir: values['bars-dir'],
    candlesDir: values['candles-dir'],
    floorsPath: values['floors-path'],
    outPath: values['no-write'] ? null : values.out,
    days: values.days ? Number(values.days) : 180,
    initialEquityUsd: values['initial-equity'] ? Number(values['initial-equity']) : 1000.0,
    mode: values.mode || 'both',
    skipCausalityProof: values['skip-causality-proof'],
  });

  if (values.json) {
    console.log(
      JSON.stringify(
        {
          ok: report.acceptanceChecks.allPassed,
          acceptanceChecks: report.acceptanceChecks,
          frozenSummary: report.modes.frozen ? { ...report.modes.frozen, trades: undefined } : null,
          rollingSummary: report.modes.rollingEvolution
            ? { ...report.modes.rollingEvolution, trades: undefined }
            : null,
        },
        null,
        2,
      ),
    );
  } else {
    console.log(formatSummaryConsole(report));
  }

  if (!report.acceptanceChecks.allPassed) {
    process.exitCode = 1;
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  cliMain().catch((err) => {
    console.error(`FATAL [v10_acceptance_backtest]: ${err.stack || err.message}`);
    process.exitCode = 1;
  });
}
