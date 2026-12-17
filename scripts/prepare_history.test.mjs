import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { historyEnd, prepareHistory, verifyHistory } from './prepare_history.mjs';
import { readV9BarsBin } from './v10_acceptance_verify.mjs';
import { IMMUTABLE_FLOORS } from './immutable_floors.mjs';

const H = 3_600_000;
const end = '2024-10-01T00:00:00Z';
const cutoff = Date.parse(end);
const [btc, eth] = IMMUTABLE_FLOORS.universe.activeSwaps;
const ok = data => ({ ok: true, status: 200, json: async () => ({ code: '0', data }) });
const noop = () => {};

function fixture(t) {
  const rootDir = fs.mkdtempSync(path.join(os.tmpdir(), 'v10-public-'));
  t.after(() => fs.rmSync(rootDir, { recursive: true, force: true }));
  return { rootDir, dir: path.join(rootDir, 'data/history/v10'), sleep: noop, log: noop, end };
}

function page(url, opts) {
  assert.equal(url.origin, 'https://www.okx.com');
  assert.equal(opts.method, 'GET');
  assert.equal(opts.redirect, 'error');
  assert.equal(opts.headers, undefined);
  const { instId, bar, after, limit } = Object.fromEntries(url.searchParams);
  assert(IMMUTABLE_FLOORS.universe.activeSwaps.includes(instId));
  if (!bar) {
    assert.equal(url.pathname, '/api/v5/public/funding-rate-history');
    assert.equal(limit, '400');
    return ok(Number(after) > cutoff ? [
      { instId, fundingTime: String(cutoff), realizedRate: '0.0002', fundingRate: '0.7' },
      { instId, fundingTime: String(cutoff - 8 * H), realizedRate: '0' },
      { instId, fundingTime: String(cutoff - 16 * H), realizedRate: '', fundingRate: '-0.4' },
    ] : []);
  }
  assert.equal(url.pathname, '/api/v5/market/history-candles');
  assert.equal(limit, '300');
  const step = { '1H': H, '4H': 4 * H, '15m': H / 4 }[bar];
  assert(step);
  const rows = [];
  for (let i = 1; i <= Number(limit); i++) {
    const ts = Number(after) - i * step;
    // A newly listed market can have a short leading 4H history.
    if (instId === eth && bar === '4H' && ts < cutoff - 980 * step) break;
    rows.push([String(ts), '100', '105', '95', '97', '1', '0', '0', '1']);
  }
  return ok(rows);
}

test('end is UTC, on the 4H grid, valid and already closed', () => {
  assert.equal(historyEnd(undefined, cutoff + H), cutoff);
  assert.equal(historyEnd('2024-10-01T00:00Z', cutoff), cutoff);
  for (const bad of ['2024-10-01', '2024-10-01T01:00Z', '2024-10-01T04:00Z',
    '2024-09-31T00:00Z', '2024-10-01T00:00+00:00', '', 'not-a-date']) {
    assert.throws(() => historyEnd(bad, cutoff), /4H UTC/);
  }
});

test('public pages, retries, resume, sorted closed bars, realized funding, integrity and reuse', async t => {
  const cfg = fixture(t);
  const sleeps = [];
  let attempts = 0;
  await assert.rejects(prepareHistory({
    ...cfg, sleep: ms => sleeps.push(ms), fetchImpl: (url, opts) => {
      attempts++;
      if (attempts === 1) return { ok: false, status: 429 };
      if (attempts === 2) return { ok: true, json: async () => ({ code: '50011' }) };
      if (url.searchParams.get('instId') === eth) return { ok: false, status: 403 };
      return page(url, opts);
    },
  }), /ETH-USDT-SWAP funding.*403/);
  assert(sleeps.includes(1000) && sleeps.includes(2000));
  assert.throws(() => verifyHistory(cfg.dir), /verification failed/);
  const m = await prepareHistory({
    ...cfg, fetchImpl: (url, opts) => {
      assert.notEqual(url.searchParams.get('instId'), btc, 'resume should reuse the completed BTC files');
      return page(url, opts);
    },
  });
  assert.equal(m.symbols.length, 24);
  assert.equal(m.status, 'complete');
  assert.equal(Object.keys(m.files).length, 96);
  assert.deepEqual(m.symbols[0], {
    instId: btc, bars1h: 4608, bars4h: 2160, bars15m: 526, funding8h: 2, missingFunding8h: 538,
  });
  assert.equal(m.symbols[1].bars4h, 980);
  const f = path.join(cfg.dir, 'bars', btc + '_4H.bin');
  const { periodMs, records } = readV9BarsBin(f);
  assert.equal(periodMs, 4 * H);
  assert.equal(records[0].tsMs, cutoff - 360 * 24 * H);
  assert.equal(records.at(-1).tsMs, cutoff - 4 * H);
  assert.equal(records.at(-1).fundingRate, 0.0002);
  assert.equal(records.at(-2).fundingRate, 0);
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(cfg.dir, 'candles', btc + '_funding.json'))), [
    { ts: cutoff - 8 * H, rate: 0 }, { ts: cutoff, rate: 0.0002 },
  ]);
  assert(!fs.existsSync(path.join(cfg.rootDir, 'data/v9')));
  assert(!fs.existsSync(path.join(cfg.rootDir, 'data/candles')));
  assert(!fs.existsSync(path.join(cfg.rootDir, 'state')));
  assert.deepEqual(await prepareHistory({ ...cfg, fetchImpl: () => assert.fail('should use cache') }), m);
  await assert.rejects(prepareHistory({ ...cfg, end: '2024-10-01T04:00Z', fetchImpl: () => ({ ok: false, status: 403 }) }));
  assert.deepEqual(verifyHistory(cfg.dir), m, 'failed new download must preserve the usable window');
  fs.appendFileSync(f, 'changed');
  assert.throws(() => verifyHistory(cfg.dir), /SHA-256 mismatch/);
});

test('missing, unconfirmed, malformed and stalled pages cannot publish a dataset', async t => {
  const cfg = fixture(t);
  for (const [expected, alter] of [
    [/only 0 confirmed/, () => []],
    [/missing closed candle/, rows => rows.filter((_, i) => i !== 3)],
    [/missing closed candle/, rows => { rows[0][8] = '0'; return rows; }],
    [/invalid candle/, rows => { rows[0][2] = '92'; return rows; }],
    [/non-advancing/, rows => { rows[0][0] = String(cutoff); return [rows[0]]; }],
  ]) {
    await assert.rejects(prepareHistory({
      ...cfg, fetchImpl: async (url, opts) => {
        const response = page(url, opts);
        return url.searchParams.get('bar') === '1H' ? ok(alter((await response.json()).data)) : response;
      },
    }), expected);
    assert(!fs.existsSync(path.join(cfg.dir, 'manifest.json')));
  }
});

test('never writes to a linked live data directory', async t => {
  const cfg = fixture(t);
  const protectedDir = path.join(cfg.rootDir, 'data/v9');
  fs.mkdirSync(protectedDir, { recursive: true });
  fs.mkdirSync(cfg.dir, { recursive: true });
  fs.symlinkSync(protectedDir, path.join(cfg.dir, 'bars'), 'dir');
  await assert.rejects(prepareHistory({ ...cfg, fetchImpl: () => assert.fail('should not fetch') }), /linked/);
  assert.deepEqual(fs.readdirSync(protectedDir), []);
});
