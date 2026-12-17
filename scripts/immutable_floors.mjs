import { createHash } from 'node:crypto';
import { lstatSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';

const sourcePath = fileURLToPath(import.meta.url);

function deepFreeze(value) {
  for (const child of Object.values(value)) {
    if (child !== null && typeof child === 'object') deepFreeze(child);
  }
  return Object.freeze(value);
}

// Keep the complete strategy-invariant risk policy in these source bytes so runtime config cannot relax hard floors.
// Account credentials and sub-account UID/profile live exclusively in ~/.okx/config.toml and config/v9.local.json (or config/v9.json).
export const IMMUTABLE_FLOORS = deepFreeze({
  schemaVersion: 'v10.0',
  account: { defaultProfile: 'sandbox', requireIsolatedSubAccount: true, mgnMode: 'isolated' },
  leverage: { minStandard: 1, maxStandard: 5, max3xEtf: 1.5, fallback3xEtfInt: 1, options: 0 },
  stopLoss: {
    required: true,
    slOrdPx: '-1',
    slTriggerPxType: 'mark',
    minLiqSafetyRatio: 2.2,
    defaultMmrProxy: 0.006,
    partialProfitTakeAllowed: false,
  },
  riskCaps: {
    perpDefaultPct: 0.02,
    perpRoutineCapPct: 0.03,
    perpAPlusCapPct: 0.045,
    maxSingleMarginLossPct: 0.20,
    maxTotalMarginPct: 0.70,
    optionDefaultPct: 0.045,
    optionMaxPct: 0.06,
    maxTotalOpenRiskPct: 0.12,
    maxCryptoBetaSameSidePct: 0.09,
    positiveToleranceUsd: 0,
    ddTier1Pct: 0.08,
    ddPreBrakePct: 0.12,
    ddCloseOnlyPct: 0.15,
    maxDrawdownHaltPct: 0.20,
    stoplossGuardLosses: 2,
    stoplossGuardHours: 36,
    minTradesPerWeek: 5.0,
  },
  slots: { maxTotal: 6, maxCrypto: 2, maxUsEquity: 4, maxMetals: 2 },
  universe: {
    activeSwaps: [
      'BTC-USDT-SWAP', 'ETH-USDT-SWAP', 'SOL-USDT-SWAP', 'DOGE-USDT-SWAP',
      'XAU-USDT-SWAP', 'XAG-USDT-SWAP', 'QQQ-USDT-SWAP', 'SPY-USDT-SWAP',
      'NVDA-USDT-SWAP', 'MU-USDT-SWAP', 'MSTR-USDT-SWAP', 'INTC-USDT-SWAP',
      'AMD-USDT-SWAP', 'GOOGL-USDT-SWAP', 'TSLA-USDT-SWAP', 'MRVL-USDT-SWAP',
      'AAPL-USDT-SWAP', 'TSM-USDT-SWAP', 'ORCL-USDT-SWAP', 'AVGO-USDT-SWAP',
      'META-USDT-SWAP', 'AMZN-USDT-SWAP', 'MSFT-USDT-SWAP', 'COIN-USDT-SWAP',
    ],
    cryptoBetaSwaps: ['BTC-USDT-SWAP', 'ETH-USDT-SWAP', 'SOL-USDT-SWAP', 'DOGE-USDT-SWAP', 'MSTR-USDT-SWAP', 'COIN-USDT-SWAP'],
    cryptoBetaOptionUnderlyings: ['BTC-USD', 'ETH-USD', 'SOL-USD'],
  },
  options: {
    nakedShortAllowed: false,
    opAuthForSpreads: '1',
    requireAtomicCombo: true,
    allowedUnderlyings: ['BTC-USD', 'ETH-USD', 'SOL-USD', 'XAU-USD'],
    minDte: 14,
    maxDte: 38,
    deltaMin: 0.62,
    deltaMax: 0.80,
    sleeveTargetWeight: 0.20,
    sleeveDriftWarnWeight: 0.25,
    maxConcurrentStructures: 2,
    budgetOveragePct: 0,
    childMaxTopBookFrac: 0.25,
  },
  execution: {
    maxNewOrderSlippageBps: 15,
    maxNewOrderSpreadBps: 15,
    sliceDepthRatioThreshold: 0.25,
    maxSlices: 6,
    maxSliceWindowSec: 240,
  },
  protectedPaths: [
    'scripts/immutable_floors.mjs',
    'state/governance.json',
  ],
});

export function getImmutableFloorsSha256(filePath = sourcePath) {
  return createHash('sha256').update(readFileSync(filePath)).digest('hex');
}

export function verifyImmutableFloorsIntegrity(manifestPath, opts = {}) {
  if (manifestPath !== null && typeof manifestPath === 'object') {
    opts = { ...manifestPath, ...opts };
    manifestPath = undefined;
  }
  manifestPath ??= opts.manifestPath;
  const pin = opts.expectedSha256 === undefined ? opts.expectedSha : opts.expectedSha256;
  let readManifest = true;
  if (manifestPath == null) {
    const stateRoot = opts.stateRoot ?? path.resolve(opts.rootDir ?? process.cwd(), 'state');
    manifestPath = path.resolve(stateRoot, 'governance.json');
    if (pin !== undefined) {
      try {
        lstatSync(manifestPath);
      } catch (error) {
        if (error.code === 'ENOENT') {
          readManifest = false;
          manifestPath = null;
        }
      }
    }
  }
  let actualSha256 = null;
  let expectedSha256 = null;
  function verdict(code, reason) {
    const result = { ok: code === 'OK', actualSha256, expectedSha256, manifestPath, code, reason };
    if (!result.ok && opts.throwOnFail) throw Object.assign(new Error(`BLOCKED [${code}]: ${reason}`), { code, result });
    return result;
  }
  try {
    actualSha256 = getImmutableFloorsSha256();
  } catch (error) {
    return verdict('FLOORS_HASH_MISMATCH', `Cannot hash floors source: ${error.message}`);
  }
  const digests = [];
  if (readManifest) {
    try {
      digests.push(JSON.parse(readFileSync(manifestPath, 'utf8'))?.floorsSha256);
    } catch (error) {
      const code = error.code === 'ENOENT' ? 'FLOORS_MANIFEST_MISSING' : 'FLOORS_MANIFEST_INVALID';
      return verdict(code, `Cannot read release manifest: ${error.message}`);
    }
  }
  if (pin !== undefined) digests.push(pin);
  for (const digest of digests) {
    if (typeof digest !== 'string' || !/^[0-9a-f]{64}$/i.test(digest)) {
      expectedSha256 = null;
      return verdict('FLOORS_MANIFEST_INVALID', 'The expected floors SHA-256 must contain 64 hexadecimal digits.');
    }
    expectedSha256 = digest.toLowerCase();
    if (actualSha256 !== expectedSha256) {
      return verdict('FLOORS_HASH_MISMATCH', 'The floors source differs from the expected SHA-256.');
    }
  }
  return verdict('OK', 'The floors source matches the expected SHA-256.');
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  const { values, positionals } = parseArgs({
    options: { 'state-root': { type: 'string' }, manifest: { type: 'string' } },
    allowPositionals: true,
  });
  const result = verifyImmutableFloorsIntegrity(values.manifest ?? positionals[0], { stateRoot: values['state-root'] });
  console.log(JSON.stringify(result));
  if (!result.ok) process.exitCode = 1;
}
