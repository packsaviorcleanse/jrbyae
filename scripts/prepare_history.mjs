#!/usr/bin/env node
// Public market data only. This script never loads a trading profile or starts a trading process.
import { createHash, randomUUID } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';
import { IMMUTABLE_FLOORS, verifyImmutableFloorsIntegrity } from './immutable_floors.mjs';
import { writeV9BarsBin } from './v10_acceptance_verify.mjs';

const ROOT = fileURLToPath(new URL('../', import.meta.url));
const SWAPS = IMMUTABLE_FLOORS.universe.activeSwaps;
const HOUR = 3_600_000;
const WINDOW = 180 * 24 * HOUR;
const SERIES = [
  { bar: '1H', period: HOUR, count: 192 * 24, min: 180 * 24 },
  { bar: '4H', period: 4 * HOUR, count: 360 * 6, min: 121 },
  { bar: '15m', period: HOUR / 4, count: 526, min: 526 },
];
const iso = ms => new Date(ms).toISOString();
const digest = file => createHash('sha256').update(fs.readFileSync(file)).digest('hex');
const names = id => [...SERIES.map(s => `bars/${id}_${s.bar}.bin`), `candles/${id}_funding.json`];

export function historyEnd(end, now = Date.now()) {
  const latest = Math.floor(now / (4 * HOUR)) * 4 * HOUR;
  if (end === undefined) return latest;
  const ms = Date.parse(end);
  if (!/^\d{4}-\d\d-\d\dT\d\d:00(?::00(?:\.000)?)?Z$/.test(end) ||
      !Number.isFinite(ms) || iso(ms).slice(0, 16) !== end.slice(0, 16) ||
      ms % (4 * HOUR) || ms <= 2 * WINDOW || ms > latest) {
    throw new Error('--end must be a closed 4H UTC boundary, e.g. 2026-12-19T00:00:00Z');
  }
  return ms;
}

// Keep the producer and consumers on the same allowlist. Never use paths from a local manifest.
export function verifyHistory(dir) {
  try {
    const m = JSON.parse(fs.readFileSync(path.join(dir, 'manifest.json'), 'utf8'));
    if (m.version !== 1 || m.status !== 'complete' || !m.endIso ||
        iso(historyEnd(m.endIso) - WINDOW) !== m.startIso ||
        m.symbols?.length !== SWAPS.length || Object.keys(m.files).length !== 4 * SWAPS.length) {
      throw new Error('incomplete or invalid manifest');
    }
    for (const [i, id] of SWAPS.entries()) {
      if (m.symbols[i].instId !== id) throw new Error(`missing symbol ${id}`);
      for (const name of names(id)) {
        if (digest(path.join(dir, name)) !== m.files[name]) throw new Error(`SHA-256 mismatch for ${name}`);
      }
    }
    return m;
  } catch (error) {
    throw new Error(`History verification failed (${error.message}). Run node scripts/prepare_history.mjs again.`);
  }
}

// OKX history cursors use "after" to return records older than the timestamp.
// https://www.okx.com/docs-v5/en/#order-book-trading-market-data-get-candlesticks-history
// https://www.okx.com/docs-v5/en/#public-data-rest-api-get-funding-rate-history
async function getPage(params, fetchImpl, sleep) {
  const candles = Boolean(params.bar);
  const url = new URL(candles ? 'https://www.okx.com/api/v5/market/history-candles'
                             : 'https://www.okx.com/api/v5/public/funding-rate-history');
  url.search = new URLSearchParams({ ...params, limit: candles ? 300 : 400 });
  for (let attempt = 0; ; attempt++) {
    await sleep(attempt ? 1000 * 2 ** (attempt - 1) : candles ? 110 : 220);
    let res, body;
    try {
      res = await fetchImpl(url, { method: 'GET', redirect: 'error', signal: AbortSignal.timeout(15_000) });
      if (res.ok) body = await res.json();
      else await res.body?.cancel();
    } catch (error) {
      if (attempt >= 3) throw error;
      continue;
    }
    if (res.ok && body?.code === '0' && Array.isArray(body.data)) return body.data;
    if (attempt >= 3 || !(res.status === 429 || res.status >= 500 || body?.code === '50011')) {
      throw new Error(`HTTP ${res.status}, OKX ${body?.code ?? 'invalid response'}`);
    }
  }
}

function number(v) {
  if (typeof v === 'string' && v.trim()) v = Number(v);
  if (!Number.isFinite(v)) throw new Error('invalid numeric field from OKX');
  return v;
}

async function download(instId, series, end, fetchImpl, sleep) {
  const start = series ? end - series.period * series.count : end - WINDOW + 1;
  let cursor = series ? end : end + 1; // Candle open < end, funding settlement <= end.
  const rows = new Map();
  for (let page = 0; cursor > start; page++) {
    if (page >= 100) throw new Error('too many pages');
    const batch = await getPage({ instId, after: cursor, ...(series && { bar: series.bar }) }, fetchImpl, sleep);
    if (!batch.length) break;
    let oldest = cursor;
    for (const row of batch) {
      const ts = number(series ? row[0] : row.fundingTime);
      if (!Number.isSafeInteger(ts) || ts <= 0) throw new Error('invalid timestamp');
      oldest = Math.min(oldest, ts);
      if (ts < start || ts >= cursor) continue;
      if (series) {
        if (row[8] !== '1') continue; // Never include forming bars.
        const [open, high, low, close, vol] = row.slice(1, 6).map(number);
        if (ts % series.period || low <= 0 || low > Math.min(open, close) || high < Math.max(open, close) || vol < 0) {
          throw new Error(`invalid candle at ${ts}`);
        }
        rows.set(ts, { tsMs: ts, open, high, low, close, vol });
      } else {
        if (row.instId !== instId) throw new Error('mismatched funding instrument');
        // fundingRate is a forecast. Only actual settlements qualify for a historical replay.
        if (row.realizedRate != null && row.realizedRate !== '') rows.set(ts, { ts, rate: number(row.realizedRate) });
      }
    }
    if (oldest >= cursor) throw new Error('non-advancing pagination cursor');
    cursor = oldest;
  }
  const result = [...rows.values()].sort(series ? (a, b) => a.tsMs - b.tsMs : (a, b) => a.ts - b.ts);
  if (series) {
    // BTC anchors the causal cutoff test and needs a warm-up before the first replay step.
    const min = instId === 'BTC-USDT-SWAP' && series.bar === '4H' ? 180 * 6 + 24 : series.min;
    if (result.length < min) {
      throw new Error(`only ${result.length} confirmed bars, need ${min}. Check listing dates and --end.`);
    }
    for (let i = result.length - 1; i >= 0; i--) {
      const expected = end - (result.length - i) * series.period;
      if (result[i].tsMs !== expected) throw new Error(`missing closed candle at ${iso(expected)}`);
    }
  }
  return result;
}

function atomicWrite(file, write) {
  const temp = `${file}.${randomUUID()}.tmp`;
  try {
    write(temp);
    fs.renameSync(temp, file);
  } finally {
    fs.rmSync(temp, { force: true });
  }
}
const writeJson = (file, value) => atomicWrite(file, temp => fs.writeFileSync(temp, JSON.stringify(value, null, 2) + '\n'));

function ensureDirectory(dir) {
  fs.mkdirSync(dir, { recursive: true });
  if (!fs.lstatSync(dir).isDirectory()) throw new Error(`Refusing linked output directory ${dir}`);
}

function readProgress(dir, endIso) {
  try {
    const m = JSON.parse(fs.readFileSync(path.join(dir, 'manifest.json'), 'utf8'));
    if (m.version === 1 && m.endIso === endIso && Array.isArray(m.symbols)) return m;
  } catch { /* A missing checkpoint can be rebuilt. */ }
  return {};
}

export async function prepareHistory({
  end, rootDir = ROOT, fetchImpl = fetch, sleep = delay, log = console.log,
} = {}) {
  const endMs = historyEnd(end);
  const endIso = iso(endMs);
  const root = path.join(rootDir, 'data', 'history');
  const target = path.join(root, 'v10');
  const stage = path.join(root, `.v10-${endMs}.partial`);
  log(`Preparing public data through ${endIso}. Resume with --end ${endIso}`);
  for (const dir of [path.join(rootDir, 'data'), root, target]) ensureDirectory(dir);
  if (readProgress(target, endIso).status === 'complete') {
    try { return verifyHistory(target); } catch { log('Cache invalid, rebuilding.'); }
  }
  for (const dir of [stage, target]) {
    ensureDirectory(dir);
    for (const sub of ['bars', 'candles']) ensureDirectory(path.join(dir, sub));
  }
  const manifest = { version: 1, status: 'preparing', startIso: iso(endMs - WINDOW), endIso, files: {}, symbols: [] };
  const prior = readProgress(stage, endIso);
  const checkpoint = path.join(stage, 'manifest.json');
  for (const [i, id] of SWAPS.entries()) {
    const files = names(id);
    const cached = prior.symbols?.find(s => s.instId === id);
    let info = cached;
    if (!cached || !files.every(name => fs.existsSync(path.join(stage, name)) &&
        digest(path.join(stage, name)) === prior.files?.[name])) {
      let part = 'funding';
      try {
        const rates = await download(id, null, endMs, fetchImpl, sleep);
        const settlements = new Map(rates.map(r => [r.ts, r.rate]));
        const funding8h = rates.filter(r => r.ts % (8 * HOUR) === 0).length;
        info = { instId: id, funding8h, missingFunding8h: WINDOW / (8 * HOUR) - funding8h };
        writeJson(path.join(stage, files.at(-1)), rates);
        for (const [j, series] of SERIES.entries()) {
          part = series.bar;
          const rows = await download(id, series, endMs, fetchImpl, sleep);
          info[`bars${part.toLowerCase()}`] = rows.length;
          // The Rust WFO consumes 4H bars. Never carry a funding rate into a missing settlement.
          if (part === '4H') {
            for (const row of rows) row.fundingRate = settlements.get(row.tsMs + series.period) ?? 0;
          }
          atomicWrite(path.join(stage, files[j]), temp => writeV9BarsBin(temp, series.period, rows));
        }
      } catch (err) {
        throw new Error(`${id} ${part} through ${endIso} failed (${err.message}). Retry with --end ${endIso}`);
      }
    }
    for (const name of files) manifest.files[name] = digest(path.join(stage, name));
    manifest.symbols.push(info);
    writeJson(checkpoint, manifest);
    const short = info.bars1h < SERIES[0].count || info.bars4h < SERIES[1].count;
    log(`[${i + 1}/${SWAPS.length}] ${id} 1H=${info.bars1h} 4H=${info.bars4h} 15m=${info.bars15m}` +
        ` missing 8H settlements=${info.missingFunding8h}${short ? ' (short history)' : ''}`);
  }

  // Retain the prior verified window throughout network failures. Publish the completion marker last.
  const published = path.join(target, 'manifest.json');
  writeJson(published, manifest);
  for (const name of Object.keys(manifest.files)) fs.renameSync(path.join(stage, name), path.join(target, name));
  manifest.status = 'complete';
  writeJson(published, manifest);
  fs.unlinkSync(checkpoint);
  for (const sub of ['bars', 'candles', '']) {
    const dir = path.join(stage, sub);
    if (!fs.readdirSync(dir).length) fs.rmdirSync(dir);
  }
  return verifyHistory(target);
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  try {
    const { values } = parseArgs({ options: { end: { type: 'string' }, check: { type: 'boolean' }, help: { type: 'boolean' } } });
    if (values.help) {
      console.log('Usage: node scripts/prepare_history.mjs [--end YYYY-MM-DDTHH:00:00Z | --check]');
    } else {
      if (values.check && values.end !== undefined) throw new Error('Choose either --end or --check.');
      verifyImmutableFloorsIntegrity(undefined, { rootDir: ROOT, throwOnFail: true });
      const m = values.check ? verifyHistory(path.join(ROOT, 'data/history/v10')) : await prepareHistory({ end: values.end });
      console.log(`Verified ${Object.keys(m.files).length} files for ${m.startIso} to ${m.endIso} in data/history/v10.`);
      if (m.symbols.some(s => s.missingFunding8h)) {
        console.warn('Funding history is limited. The 8H replay models missing settlements as zero.');
      }
    }
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
