// free signals: https://194-242-56-10.sslip.io/m/gh
//! High-speed `V9BARS01` binary bar storage and zero-lookahead legacy JSON candle migrator.
//!
//! Pure Rust `std` implementation (zero external crates, zero `unwrap()` on untrusted input).

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::json::escape_json;
use crate::types::{
    ACTIVE_SWAPS, BAR_HEADER_BYTES, BAR_MAGIC, BAR_RECORD_BYTES, BarRecord, BarSeries,
    NUM_ACTIVE_SWAPS,
};

const BINARY_FORMAT_VERSION: u32 = 1;
const PERIOD_15M_MS: u32 = 900_000;
const PERIOD_1H_MS: u32 = 3_600_000;
const PERIOD_4H_MS: u32 = 14_400_000;
/// Retain latest 192 days (180d WFO + 12d / 288-bar indicator warmup) of 1H bars on migration.
const MAX_MIGRATED_1H_BARS: usize = 4_608;
/// Synthesize 512 causal 15m bars (128 1H bars = 5.33 days, >2.5x EMA200) when `_15m.json` is absent.
const SYNTH_15M_SOURCE_1H_BARS: usize = 128;

#[derive(Debug, Clone)]
pub struct MarketStore {
    pub bars_15m: Vec<BarSeries>, // indexed 0..NUM_ACTIVE_SWAPS
    pub bars_1h: Vec<BarSeries>,  // indexed 0..NUM_ACTIVE_SWAPS
    pub bars_4h: Vec<BarSeries>,  // indexed 0..NUM_ACTIVE_SWAPS
}

impl Default for MarketStore {
    fn default() -> Self {
        let mut bars_15m = Vec::with_capacity(NUM_ACTIVE_SWAPS);
        let mut bars_1h = Vec::with_capacity(NUM_ACTIVE_SWAPS);
        let mut bars_4h = Vec::with_capacity(NUM_ACTIVE_SWAPS);
        for _ in 0..NUM_ACTIVE_SWAPS {
            bars_15m.push(BarSeries {
                period_ms: PERIOD_15M_MS as i64,
                ..Default::default()
            });
            bars_1h.push(BarSeries {
                period_ms: PERIOD_1H_MS as i64,
                ..Default::default()
            });
            bars_4h.push(BarSeries {
                period_ms: PERIOD_4H_MS as i64,
                ..Default::default()
            });
        }
        Self {
            bars_15m,
            bars_1h,
            bars_4h,
        }
    }
}

#[inline]
fn sanitize_f64(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

fn make_tmp_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".tmp");
    PathBuf::from(os)
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Failed to create parent directory '{}': {}",
                    parent.display(),
                    e
                )
            })?;
        }
    }
    let tmp_path = make_tmp_path(path);
    fs::write(&tmp_path, bytes)
        .map_err(|e| format!("Failed to write temporary file '{}': {}", tmp_path.display(), e))?;
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to atomically rename '{}' -> '{}': {}",
            tmp_path.display(),
            path.display(),
            e
        ));
    }
    Ok(())
}

/// Atomically writes `records` in 64-byte-header + 64-byte-record little-endian `V9BARS01` format.
pub fn write_bars_bin(path: &Path, period_ms: u32, records: &[BarRecord]) -> Result<(), String> {
    if period_ms == 0 {
        return Err(format!(
            "Invalid period_ms=0 when writing '{}'",
            path.display()
        ));
    }
    let body_bytes = records
        .len()
        .checked_mul(BAR_RECORD_BYTES)
        .ok_or_else(|| "BarRecord buffer size overflow".to_string())?;
    let total_bytes = BAR_HEADER_BYTES
        .checked_add(body_bytes)
        .ok_or_else(|| "V9BARS01 total buffer size overflow".to_string())?;

    let mut buf = Vec::with_capacity(total_bytes);

    // 64-byte V9BARS01 header:
    // 0..8:   magic b"V9BARS01"
    // 8..12:  version u32 = 1
    // 12..16: period_ms u32
    // 16..24: count u64
    // 24..64: 40 reserved zero bytes
    buf.extend_from_slice(BAR_MAGIC);
    buf.extend_from_slice(&BINARY_FORMAT_VERSION.to_le_bytes());
    buf.extend_from_slice(&period_ms.to_le_bytes());
    buf.extend_from_slice(&(records.len() as u64).to_le_bytes());
    buf.extend_from_slice(&[0u8; 40]);

    for r in records {
        buf.extend_from_slice(&r.ts_ms.to_le_bytes());
        buf.extend_from_slice(&sanitize_f64(r.open).to_le_bytes());
        buf.extend_from_slice(&sanitize_f64(r.high).to_le_bytes());
        buf.extend_from_slice(&sanitize_f64(r.low).to_le_bytes());
        buf.extend_from_slice(&sanitize_f64(r.close).to_le_bytes());
        buf.extend_from_slice(&sanitize_f64(r.vol).to_le_bytes());
        buf.extend_from_slice(&sanitize_f64(r.oi_usd).to_le_bytes());
        buf.extend_from_slice(&sanitize_f64(r.funding_rate).to_le_bytes());
    }

    write_atomic_bytes(path, &buf)
}

fn ensure_sorted_unique_records(records: &mut Vec<BarRecord>) {
    if records.len() <= 1 {
        return;
    }
    let strictly_ascending = records.windows(2).all(|w| w[0].ts_ms < w[1].ts_ms);
    if strictly_ascending {
        return;
    }
    records.sort_by_key(|r| r.ts_ms);
    let mut write_idx = 0usize;
    for read_idx in 1..records.len() {
        if records[read_idx].ts_ms == records[write_idx].ts_ms {
            // Keep the latest occurrence for duplicate timestamps.
            records[write_idx] = records[read_idx];
        } else {
            write_idx += 1;
            if write_idx != read_idx {
                records[write_idx] = records[read_idx];
            }
        }
    }
    records.truncate(write_idx + 1);
}

/// Reads and validates a `V9BARS01` binary bar file, returning `(period_ms, records)`.
pub fn read_bars_bin(path: &Path) -> Result<(u32, Vec<BarRecord>), String> {
    let bytes = fs::read(path)
        .map_err(|e| format!("Failed to read binary bars '{}': {}", path.display(), e))?;
    if bytes.len() < BAR_HEADER_BYTES {
        return Err(format!(
            "Binary bar file '{}' too short: {} bytes (< {} header bytes)",
            path.display(),
            bytes.len(),
            BAR_HEADER_BYTES
        ));
    }
    if &bytes[0..8] != BAR_MAGIC {
        return Err(format!(
            "Invalid magic header in '{}': expected V9BARS01",
            path.display()
        ));
    }

    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if version != BINARY_FORMAT_VERSION {
        return Err(format!(
            "Unsupported V9BARS version {} in '{}' (expected {})",
            version,
            path.display(),
            BINARY_FORMAT_VERSION
        ));
    }

    let period_ms = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    if period_ms == 0 {
        return Err(format!(
            "Invalid period_ms=0 in header of '{}'",
            path.display()
        ));
    }

    let count_u64 = u64::from_le_bytes([
        bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
    ]);
    let count = usize::try_from(count_u64)
        .map_err(|_| format!("Record count {} overflows usize in '{}'", count_u64, path.display()))?;
    let expected_bytes = count
        .checked_mul(BAR_RECORD_BYTES)
        .and_then(|n| n.checked_add(BAR_HEADER_BYTES))
        .ok_or_else(|| format!("File byte length overflow in '{}'", path.display()))?;

    if bytes.len() != expected_bytes {
        return Err(format!(
            "Size mismatch in '{}': header count={} expects {} bytes, actual {} bytes",
            path.display(),
            count,
            expected_bytes,
            bytes.len()
        ));
    }

    let mut records = Vec::with_capacity(count);
    for chunk in bytes[BAR_HEADER_BYTES..].chunks_exact(BAR_RECORD_BYTES) {
        let ts_ms = i64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        let open = f64::from_le_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
        ]);
        let high = f64::from_le_bytes([
            chunk[16], chunk[17], chunk[18], chunk[19], chunk[20], chunk[21], chunk[22], chunk[23],
        ]);
        let low = f64::from_le_bytes([
            chunk[24], chunk[25], chunk[26], chunk[27], chunk[28], chunk[29], chunk[30], chunk[31],
        ]);
        let close = f64::from_le_bytes([
            chunk[32], chunk[33], chunk[34], chunk[35], chunk[36], chunk[37], chunk[38], chunk[39],
        ]);
        let vol = f64::from_le_bytes([
            chunk[40], chunk[41], chunk[42], chunk[43], chunk[44], chunk[45], chunk[46], chunk[47],
        ]);
        let oi_usd = f64::from_le_bytes([
            chunk[48], chunk[49], chunk[50], chunk[51], chunk[52], chunk[53], chunk[54], chunk[55],
        ]);
        let funding_rate = f64::from_le_bytes([
            chunk[56], chunk[57], chunk[58], chunk[59], chunk[60], chunk[61], chunk[62], chunk[63],
        ]);
        records.push(BarRecord {
            ts_ms,
            open: sanitize_f64(open),
            high: sanitize_f64(high),
            low: sanitize_f64(low),
            close: sanitize_f64(close),
            vol: sanitize_f64(vol),
            oi_usd: sanitize_f64(oi_usd),
            funding_rate: sanitize_f64(funding_rate),
        });
    }

    ensure_sorted_unique_records(&mut records);
    Ok((period_ms, records))
}

fn synthesize_15m_from_1h_series(s1h: &BarSeries) -> BarSeries {
    let n = s1h.len();
    let start_idx = n.saturating_sub(SYNTH_15M_SOURCE_1H_BARS);
    let mut prev_oi = if start_idx > 0 {
        s1h.oi_usd[start_idx - 1]
    } else {
        0.0
    };
    let mut prev_fr = if start_idx > 0 {
        s1h.funding_rate[start_idx - 1]
    } else {
        0.0
    };
    let cap = (n - start_idx).saturating_mul(4);
    let mut recs = Vec::with_capacity(cap);

    for i in start_idx..n {
        let o = s1h.open[i];
        let c = s1h.close[i];
        let h = s1h.high[i].max(o).max(c);
        let l = s1h.low[i].min(o).min(c);
        let mid = 0.5 * (l + h);
        let vol = s1h.vol[i];
        let q_vol = if vol.is_finite() && vol > 0.0 {
            vol * 0.25
        } else {
            0.0
        };
        let pts = if c >= o {
            [o, l, mid, h, c]
        } else {
            [o, h, mid, l, c]
        };
        let base_ts = s1h.ts_ms[i];
        let cur_oi = s1h.oi_usd[i];
        let cur_fr = s1h.funding_rate[i];

        for k in 0..4 {
            let sub_o = pts[k];
            let sub_c = pts[k + 1];
            let (oi_usd, funding_rate) = if k == 3 {
                (cur_oi, cur_fr)
            } else {
                (prev_oi, prev_fr)
            };
            recs.push(BarRecord {
                ts_ms: base_ts.saturating_add((k as i64) * (PERIOD_15M_MS as i64)),
                open: sub_o,
                high: sub_o.max(sub_c),
                low: sub_o.min(sub_c),
                close: sub_c,
                vol: q_vol,
                oi_usd,
                funding_rate,
            });
        }
        prev_oi = cur_oi;
        prev_fr = cur_fr;
    }

    ensure_sorted_unique_records(&mut recs);
    BarSeries::from_records(PERIOD_15M_MS as i64, &recs)
}

/// Reads at most the trailing `max_bars` (`0` = all bars) directly from a `V9BARS01` file
/// by seeking past older records so cold historical pages are never allocated or copied.
pub fn read_bars_series_tail(
    path: &Path,
    max_bars: usize,
    buf: &mut Vec<u8>,
) -> Result<BarSeries, String> {
    let mut f = File::open(path)
        .map_err(|e| format!("Failed to open binary bars '{}': {}", path.display(), e))?;
    let file_len = f
        .metadata()
        .map_err(|e| format!("Failed to stat binary bars '{}': {}", path.display(), e))?
        .len();
    if file_len < BAR_HEADER_BYTES as u64 {
        return Err(format!(
            "Binary bar file '{}' too short: {} bytes (< {} header bytes)",
            path.display(),
            file_len,
            BAR_HEADER_BYTES
        ));
    }

    let mut hdr = [0u8; BAR_HEADER_BYTES];
    f.read_exact(&mut hdr)
        .map_err(|e| format!("Failed to read header of '{}': {}", path.display(), e))?;
    if &hdr[0..8] != BAR_MAGIC {
        return Err(format!(
            "Invalid magic header in '{}': expected V9BARS01",
            path.display()
        ));
    }
    let version = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if version != BINARY_FORMAT_VERSION {
        return Err(format!(
            "Unsupported V9BARS version {} in '{}' (expected {})",
            version,
            path.display(),
            BINARY_FORMAT_VERSION
        ));
    }
    let period_ms = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
    if period_ms == 0 {
        return Err(format!(
            "Invalid period_ms=0 in header of '{}'",
            path.display()
        ));
    }
    let count_u64 = u64::from_le_bytes([
        hdr[16], hdr[17], hdr[18], hdr[19], hdr[20], hdr[21], hdr[22], hdr[23],
    ]);
    let count = usize::try_from(count_u64).map_err(|_| {
        format!(
            "Record count {} overflows usize in '{}'",
            count_u64,
            path.display()
        )
    })?;
    let expected_bytes = count
        .checked_mul(BAR_RECORD_BYTES)
        .and_then(|n| n.checked_add(BAR_HEADER_BYTES))
        .ok_or_else(|| format!("File byte length overflow in '{}'", path.display()))?;
    if file_len != expected_bytes as u64 {
        return Err(format!(
            "Size mismatch in '{}': header count={} expects {} bytes, actual {} bytes",
            path.display(),
            count,
            expected_bytes,
            file_len
        ));
    }

    let take = if max_bars == 0 || max_bars >= count {
        count
    } else {
        max_bars
    };
    let skip = count - take;
    if skip > 0 {
        let offset = (BAR_HEADER_BYTES + skip * BAR_RECORD_BYTES) as u64;
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("Failed seeking '{}' to {}: {}", path.display(), offset, e))?;
    }

    let payload_bytes = take * BAR_RECORD_BYTES;
    buf.resize(payload_bytes, 0u8);
    if payload_bytes > 0 {
        f.read_exact(buf)
            .map_err(|e| format!("Failed reading records from '{}': {}", path.display(), e))?;
    }

    let mut ts_ms = Vec::with_capacity(take);
    let mut open = Vec::with_capacity(take);
    let mut high = Vec::with_capacity(take);
    let mut low = Vec::with_capacity(take);
    let mut close = Vec::with_capacity(take);
    let mut vol = Vec::with_capacity(take);
    let mut oi_usd = Vec::with_capacity(take);
    let mut funding_rate = Vec::with_capacity(take);

    let mut strictly_ascending = true;
    let mut prev_ts = i64::MIN;

    for chunk in buf.chunks_exact(BAR_RECORD_BYTES) {
        let t = i64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        if t <= prev_ts {
            strictly_ascending = false;
        }
        prev_ts = t;
        ts_ms.push(t);
        open.push(sanitize_f64(f64::from_le_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
        ])));
        high.push(sanitize_f64(f64::from_le_bytes([
            chunk[16], chunk[17], chunk[18], chunk[19], chunk[20], chunk[21], chunk[22], chunk[23],
        ])));
        low.push(sanitize_f64(f64::from_le_bytes([
            chunk[24], chunk[25], chunk[26], chunk[27], chunk[28], chunk[29], chunk[30], chunk[31],
        ])));
        close.push(sanitize_f64(f64::from_le_bytes([
            chunk[32], chunk[33], chunk[34], chunk[35], chunk[36], chunk[37], chunk[38], chunk[39],
        ])));
        vol.push(sanitize_f64(f64::from_le_bytes([
            chunk[40], chunk[41], chunk[42], chunk[43], chunk[44], chunk[45], chunk[46], chunk[47],
        ])));
        oi_usd.push(sanitize_f64(f64::from_le_bytes([
            chunk[48], chunk[49], chunk[50], chunk[51], chunk[52], chunk[53], chunk[54], chunk[55],
        ])));
        funding_rate.push(sanitize_f64(f64::from_le_bytes([
            chunk[56], chunk[57], chunk[58], chunk[59], chunk[60], chunk[61], chunk[62], chunk[63],
        ])));
    }

    if !strictly_ascending && take > 1 {
        let (_, mut recs) = read_bars_bin(path)?;
        if max_bars > 0 && recs.len() > max_bars {
            let drain_n = recs.len() - max_bars;
            recs.drain(0..drain_n);
        }
        return Ok(BarSeries::from_records(period_ms as i64, &recs));
    }

    Ok(BarSeries {
        period_ms: period_ms as i64,
        ts_ms,
        open,
        high,
        low,
        close,
        vol,
        oi_usd,
        funding_rate,
    })
}

/// Loads trailing `(max_15m, max_1h, max_4h)` bars for a single swap `swap_idx`, reusing `scratch_buf`.
pub fn load_single_swap_tail(
    bars_dir: &Path,
    swap_idx: usize,
    max_15m: usize,
    max_1h: usize,
    max_4h: usize,
    scratch_buf: &mut Vec<u8>,
) -> Result<(BarSeries, BarSeries, BarSeries, usize), String> {
    let spec = &ACTIVE_SWAPS[swap_idx];
    let p_4h = bars_dir.join(format!("{}_4H.bin", spec.inst_id));
    let p_1h = bars_dir.join(format!("{}_1H.bin", spec.inst_id));
    let p_15m = bars_dir.join(format!("{}_15m.bin", spec.inst_id));
    let mut files_loaded = 0usize;

    let series_4h = if p_4h.is_file() {
        let s = read_bars_series_tail(&p_4h, max_4h, scratch_buf)?;
        files_loaded += 1;
        s
    } else {
        BarSeries {
            period_ms: PERIOD_4H_MS as i64,
            ..Default::default()
        }
    };

    let series_1h = if p_1h.is_file() {
        let s = read_bars_series_tail(&p_1h, max_1h, scratch_buf)?;
        files_loaded += 1;
        s
    } else {
        BarSeries {
            period_ms: PERIOD_1H_MS as i64,
            ..Default::default()
        }
    };

    let series_15m = if p_15m.is_file() {
        let s = read_bars_series_tail(&p_15m, max_15m, scratch_buf)?;
        files_loaded += 1;
        s
    } else if !series_1h.is_empty() {
        let mut s = synthesize_15m_from_1h_series(&series_1h);
        if max_15m > 0 && s.ts_ms.len() > max_15m {
            let d = s.ts_ms.len() - max_15m;
            s.ts_ms.drain(0..d);
            s.open.drain(0..d);
            s.high.drain(0..d);
            s.low.drain(0..d);
            s.close.drain(0..d);
            s.vol.drain(0..d);
            s.oi_usd.drain(0..d);
            s.funding_rate.drain(0..d);
        }
        s
    } else {
        BarSeries {
            period_ms: PERIOD_15M_MS as i64,
            ..Default::default()
        }
    };

    Ok((series_15m, series_1h, series_4h, files_loaded))
}

/// Loads all 24 `ACTIVE_SWAPS` (`15m`, `1H`, `4H`) with optional per-timeframe tail limits (`0` = full history).
pub fn load_market_store_tail(
    bars_dir: &Path,
    max_15m: usize,
    max_1h: usize,
    max_4h: usize,
) -> Result<MarketStore, String> {
    if !bars_dir.is_dir() {
        return Err(format!(
            "Bars directory does not exist: '{}'",
            bars_dir.display()
        ));
    }

    let mut bars_15m = Vec::with_capacity(NUM_ACTIVE_SWAPS);
    let mut bars_1h = Vec::with_capacity(NUM_ACTIVE_SWAPS);
    let mut bars_4h = Vec::with_capacity(NUM_ACTIVE_SWAPS);
    let init_cap = if max_1h > 0 && max_4h > 0 && max_15m > 0 {
        max_15m.max(max_1h).max(max_4h) * BAR_RECORD_BYTES
    } else {
        MAX_MIGRATED_1H_BARS * BAR_RECORD_BYTES
    };
    let mut scratch_buf = Vec::with_capacity(init_cap);
    let mut files_loaded = 0usize;

    for idx in 0..NUM_ACTIVE_SWAPS {
        let (s15, s1, s4, loaded) =
            load_single_swap_tail(bars_dir, idx, max_15m, max_1h, max_4h, &mut scratch_buf)?;
        files_loaded += loaded;
        bars_15m.push(s15);
        bars_1h.push(s1);
        bars_4h.push(s4);
    }

    if files_loaded == 0 {
        return Err(format!(
            "No V9BARS01 binary files found in '{}'",
            bars_dir.display()
        ));
    }

    Ok(MarketStore {
        bars_15m,
        bars_1h,
        bars_4h,
    })
}

/// Loads all 24 `ACTIVE_SWAPS` (`15m`, `1H`, `4H`) from `bars_dir` into SoA `MarketStore`.
pub fn load_market_store(bars_dir: &Path) -> Result<MarketStore, String> {
    load_market_store_tail(bars_dir, 0, 0, 0)
}

// ============================================================================
// Fast Zero-BTreeMap Streaming JSON Scanner for Legacy Migration (< 25ms / 35MB)
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct RawCandle {
    ts_ms: i64,
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    vol: f64,
    oi_usd: Option<f64>,
    funding_rate: Option<f64>,
}

#[inline]
fn skip_ws(b: &[u8], pos: &mut usize) {
    while *pos < b.len() {
        match b[*pos] {
            b' ' | b'\t' | b'\r' | b'\n' => *pos += 1,
            _ => break,
        }
    }
}

/// Skips a JSON string starting at `"` (`b[*pos] == b'"'`) and returns the inner slice
/// if it contains no backslash escapes, or `None` if escapes were encountered.
fn scan_json_str_raw<'a>(b: &'a [u8], pos: &mut usize) -> Result<Option<&'a [u8]>, String> {
    if *pos >= b.len() || b[*pos] != b'"' {
        return Err(format!("Expected '\"' at byte {}", *pos));
    }
    *pos += 1;
    let start = *pos;
    let mut has_escape = false;
    while *pos < b.len() {
        let c = b[*pos];
        if c == b'"' {
            let end = *pos;
            *pos += 1;
            return if has_escape {
                Ok(None)
            } else {
                Ok(Some(&b[start..end]))
            };
        }
        if c == b'\\' {
            has_escape = true;
            *pos += 2;
            if *pos > b.len() {
                return Err("Unterminated string escape".to_string());
            }
        } else {
            *pos += 1;
        }
    }
    Err("Unterminated JSON string".to_string())
}

/// Skips any arbitrary JSON value (primitive, string, nested array, nested object) with zero allocations.
fn skip_json_value(b: &[u8], pos: &mut usize) -> Result<(), String> {
    skip_ws(b, pos);
    if *pos >= b.len() {
        return Err("Unexpected EOF while skipping JSON value".to_string());
    }
    match b[*pos] {
        b'"' => {
            let _ = scan_json_str_raw(b, pos)?;
            Ok(())
        }
        b'{' | b'[' => {
            let mut depth = 0usize;
            while *pos < b.len() {
                match b[*pos] {
                    b'"' => {
                        let _ = scan_json_str_raw(b, pos)?;
                    }
                    b'{' | b'[' => {
                        depth += 1;
                        *pos += 1;
                    }
                    b'}' | b']' => {
                        if depth == 0 {
                            return Err("Mismatched closing bracket in JSON".to_string());
                        }
                        depth -= 1;
                        *pos += 1;
                        if depth == 0 {
                            return Ok(());
                        }
                    }
                    _ => *pos += 1,
                }
            }
            Err("Unterminated JSON container".to_string())
        }
        _ => {
            let start = *pos;
            while *pos < b.len() {
                match b[*pos] {
                    b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' => break,
                    _ => *pos += 1,
                }
            }
            if *pos == start {
                return Err(format!("Unexpected token at byte {}", *pos));
            }
            Ok(())
        }
    }
}

fn parse_num_bytes_f64(slice: &[u8]) -> Option<f64> {
    let mut s = slice;
    while !s.is_empty() && s[0].is_ascii_whitespace() {
        s = &s[1..];
    }
    while !s.is_empty() && s[s.len() - 1].is_ascii_whitespace() {
        s = &s[..s.len() - 1];
    }
    if s.is_empty() || s == b"null" {
        return None;
    }
    let text = std::str::from_utf8(s).ok()?;
    let val = text.parse::<f64>().ok()?;
    if val.is_finite() { Some(val) } else { None }
}

fn parse_num_bytes_i64(slice: &[u8]) -> Option<i64> {
    let mut s = slice;
    while !s.is_empty() && s[0].is_ascii_whitespace() {
        s = &s[1..];
    }
    while !s.is_empty() && s[s.len() - 1].is_ascii_whitespace() {
        s = &s[..s.len() - 1];
    }
    if s.is_empty() || s == b"null" {
        return None;
    }
    let (neg, digits) = if s[0] == b'-' {
        (true, &s[1..])
    } else if s[0] == b'+' {
        (false, &s[1..])
    } else {
        (false, s)
    };
    if !digits.is_empty() && digits.iter().all(|c| c.is_ascii_digit()) {
        let mut acc: i64 = 0;
        for &d in digits {
            acc = acc.checked_mul(10)?.checked_add((d - b'0') as i64)?;
        }
        return if neg { acc.checked_neg() } else { Some(acc) };
    }
    parse_num_bytes_f64(s).map(|v| v as i64)
}

fn read_opt_f64(b: &[u8], pos: &mut usize) -> Result<Option<f64>, String> {
    skip_ws(b, pos);
    if *pos >= b.len() {
        return Err("Unexpected EOF reading number".to_string());
    }
    match b[*pos] {
        b'n' => {
            if b.get(*pos..*pos + 4) == Some(b"null") {
                *pos += 4;
                Ok(None)
            } else {
                Err(format!("Invalid null token at byte {}", *pos))
            }
        }
        b'"' => {
            let raw = scan_json_str_raw(b, pos)?;
            Ok(raw.and_then(parse_num_bytes_f64))
        }
        c if c == b'-' || c == b'+' || c.is_ascii_digit() => {
            let start = *pos;
            while *pos < b.len() {
                match b[*pos] {
                    b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E' => *pos += 1,
                    _ => break,
                }
            }
            Ok(parse_num_bytes_f64(&b[start..*pos]))
        }
        _ => {
            skip_json_value(b, pos)?;
            Ok(None)
        }
    }
}

fn read_opt_i64(b: &[u8], pos: &mut usize) -> Result<Option<i64>, String> {
    skip_ws(b, pos);
    if *pos >= b.len() {
        return Err("Unexpected EOF reading integer".to_string());
    }
    match b[*pos] {
        b'n' => {
            if b.get(*pos..*pos + 4) == Some(b"null") {
                *pos += 4;
                Ok(None)
            } else {
                Err(format!("Invalid null token at byte {}", *pos))
            }
        }
        b'"' => {
            let raw = scan_json_str_raw(b, pos)?;
            Ok(raw.and_then(parse_num_bytes_i64))
        }
        c if c == b'-' || c == b'+' || c.is_ascii_digit() => {
            let start = *pos;
            while *pos < b.len() {
                match b[*pos] {
                    b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E' => *pos += 1,
                    _ => break,
                }
            }
            Ok(parse_num_bytes_i64(&b[start..*pos]))
        }
        _ => {
            skip_json_value(b, pos)?;
            Ok(None)
        }
    }
}

fn is_series_array_key(key: &[u8]) -> bool {
    matches!(
        key,
        b"bars" | b"rows" | b"rates" | b"candles" | b"data" | b"series"
    )
}

/// Locates the byte offset of `[` for the primary series array in either a top-level `[`
/// or a top-level `{ "bars" | "rows" | "rates" | "candles" | "data" | "series": [ ... ] }`.
fn locate_primary_array(b: &[u8]) -> Result<Option<usize>, String> {
    let mut pos = 0usize;
    skip_ws(b, &mut pos);
    if pos >= b.len() {
        return Ok(None);
    }
    if b[pos] == b'[' {
        return Ok(Some(pos));
    }
    if b[pos] != b'{' {
        return Err("Expected top-level JSON array or object".to_string());
    }
    pos += 1;
    skip_ws(b, &mut pos);
    if pos < b.len() && b[pos] == b'}' {
        return Ok(None);
    }
    loop {
        skip_ws(b, &mut pos);
        if pos >= b.len() {
            return Err("Unterminated top-level JSON object".to_string());
        }
        let key_opt = scan_json_str_raw(b, &mut pos)?;
        skip_ws(b, &mut pos);
        if pos >= b.len() || b[pos] != b':' {
            return Err(format!("Expected ':' at byte {}", pos));
        }
        pos += 1;
        skip_ws(b, &mut pos);
        if pos >= b.len() {
            return Err("Unexpected EOF after ':'".to_string());
        }
        if let Some(k) = key_opt {
            if is_series_array_key(k) && b[pos] == b'[' {
                return Ok(Some(pos));
            }
        }
        skip_json_value(b, &mut pos)?;
        skip_ws(b, &mut pos);
        if pos >= b.len() {
            return Err("Unterminated top-level JSON object".to_string());
        }
        match b[pos] {
            b',' => pos += 1,
            b'}' => return Ok(None),
            other => {
                return Err(format!(
                    "Expected ',' or '}}' in top-level object, got '{}'",
                    other as char
                ));
            }
        }
    }
}

fn for_each_array_element<F>(b: &[u8], arr_start: usize, mut on_elem: F) -> Result<(), String>
where
    F: FnMut(&[u8], &mut usize) -> Result<(), String>,
{
    let mut pos = arr_start;
    if pos >= b.len() || b[pos] != b'[' {
        return Err("Internal error: array cursor not at '['".to_string());
    }
    pos += 1;
    skip_ws(b, &mut pos);
    if pos < b.len() && b[pos] == b']' {
        return Ok(());
    }
    loop {
        skip_ws(b, &mut pos);
        if pos >= b.len() {
            return Err("Unterminated JSON array".to_string());
        }
        on_elem(b, &mut pos)?;
        skip_ws(b, &mut pos);
        if pos >= b.len() {
            return Err("Unterminated JSON array".to_string());
        }
        match b[pos] {
            b',' => pos += 1,
            b']' => return Ok(()),
            other => {
                return Err(format!(
                    "Expected ',' or ']' in array, got '{}' at byte {}",
                    other as char, pos
                ));
            }
        }
    }
}

fn parse_candle_element(b: &[u8], pos: &mut usize) -> Result<Option<RawCandle>, String> {
    skip_ws(b, pos);
    if *pos >= b.len() {
        return Err("Unexpected EOF in candle array".to_string());
    }
    if b[*pos] == b'[' {
        // Array format: [ts, o, h, l, c, vol, ...]
        *pos += 1;
        skip_ws(b, pos);
        if *pos < b.len() && b[*pos] == b']' {
            *pos += 1;
            return Ok(None);
        }
        let mut idx = 0usize;
        let mut ts_opt: Option<i64> = None;
        let mut o_opt: Option<f64> = None;
        let mut h_opt: Option<f64> = None;
        let mut l_opt: Option<f64> = None;
        let mut c_opt: Option<f64> = None;
        let mut vol_opt: Option<f64> = None;
        loop {
            match idx {
                0 => ts_opt = read_opt_i64(b, pos)?,
                1 => o_opt = read_opt_f64(b, pos)?,
                2 => h_opt = read_opt_f64(b, pos)?,
                3 => l_opt = read_opt_f64(b, pos)?,
                4 => c_opt = read_opt_f64(b, pos)?,
                5 => vol_opt = read_opt_f64(b, pos)?,
                _ => skip_json_value(b, pos)?,
            }
            idx += 1;
            skip_ws(b, pos);
            if *pos >= b.len() {
                return Err("Unterminated candle tuple".to_string());
            }
            match b[*pos] {
                b',' => *pos += 1,
                b']' => {
                    *pos += 1;
                    break;
                }
                other => {
                    return Err(format!(
                        "Expected ',' or ']' in candle tuple, got '{}'",
                        other as char
                    ));
                }
            }
        }
        return Ok(build_raw_candle(
            ts_opt,
            o_opt,
            h_opt,
            l_opt,
            c_opt,
            vol_opt,
            None,
            None,
        ));
    }

    if b[*pos] == b'{' {
        *pos += 1;
        skip_ws(b, pos);
        if *pos < b.len() && b[*pos] == b'}' {
            *pos += 1;
            return Ok(None);
        }
        let mut ts_opt: Option<i64> = None;
        let mut o_opt: Option<f64> = None;
        let mut h_opt: Option<f64> = None;
        let mut l_opt: Option<f64> = None;
        let mut c_opt: Option<f64> = None;
        let mut vol_opt: Option<f64> = None;
        let mut oi_usd_opt: Option<f64> = None;
        let mut oi_fallback_opt: Option<f64> = None;
        let mut fr_opt: Option<f64> = None;

        loop {
            skip_ws(b, pos);
            let key = scan_json_str_raw(b, pos)?;
            skip_ws(b, pos);
            if *pos >= b.len() || b[*pos] != b':' {
                return Err("Expected ':' in candle object".to_string());
            }
            *pos += 1;
            match key {
                Some(b"ts" | b"tsMs" | b"ts_ms" | b"time" | b"t") => {
                    ts_opt = read_opt_i64(b, pos)?;
                }
                Some(b"o" | b"open") => o_opt = read_opt_f64(b, pos)?,
                Some(b"h" | b"high") => h_opt = read_opt_f64(b, pos)?,
                Some(b"l" | b"low") => l_opt = read_opt_f64(b, pos)?,
                Some(b"c" | b"close") => c_opt = read_opt_f64(b, pos)?,
                Some(b"vol" | b"v" | b"volume") => vol_opt = read_opt_f64(b, pos)?,
                Some(b"oiUsd" | b"oi_usd") => oi_usd_opt = read_opt_f64(b, pos)?,
                Some(b"oi") => oi_fallback_opt = read_opt_f64(b, pos)?,
                Some(b"fundingRate" | b"funding_rate" | b"rate") => {
                    fr_opt = read_opt_f64(b, pos)?;
                }
                _ => skip_json_value(b, pos)?,
            }
            skip_ws(b, pos);
            if *pos >= b.len() {
                return Err("Unterminated candle object".to_string());
            }
            match b[*pos] {
                b',' => *pos += 1,
                b'}' => {
                    *pos += 1;
                    break;
                }
                other => {
                    return Err(format!(
                        "Expected ',' or '}}' in candle object, got '{}'",
                        other as char
                    ));
                }
            }
        }
        let oi_merged = oi_usd_opt
            .filter(|v| *v > 0.0)
            .or_else(|| oi_fallback_opt.filter(|v| *v > 0.0));
        return Ok(build_raw_candle(
            ts_opt,
            o_opt,
            h_opt,
            l_opt,
            c_opt,
            vol_opt,
            oi_merged,
            fr_opt,
        ));
    }

    skip_json_value(b, pos)?;
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn build_raw_candle(
    ts_opt: Option<i64>,
    o_opt: Option<f64>,
    h_opt: Option<f64>,
    l_opt: Option<f64>,
    c_opt: Option<f64>,
    vol_opt: Option<f64>,
    oi_usd: Option<f64>,
    funding_rate: Option<f64>,
) -> Option<RawCandle> {
    let ts_ms = ts_opt?;
    let open = o_opt?;
    let high_raw = h_opt?;
    let low_raw = l_opt?;
    let close = c_opt?;
    if ts_ms <= 0 || open <= 0.0 || high_raw <= 0.0 || low_raw <= 0.0 || close <= 0.0 {
        return None;
    }
    let high = high_raw.max(open).max(close);
    let low = low_raw.min(open).min(close);
    let vol = match vol_opt {
        Some(v) if v.is_finite() && v >= 0.0 => v,
        _ => 0.0,
    };
    Some(RawCandle {
        ts_ms,
        open,
        high,
        low,
        close,
        vol,
        oi_usd,
        funding_rate,
    })
}

fn parse_candles_json_file(path: &Path) -> Result<Vec<RawCandle>, String> {
    let bytes =
        fs::read(path).map_err(|e| format!("Failed reading '{}': {}", path.display(), e))?;
    let arr_pos = match locate_primary_array(&bytes)
        .map_err(|e| format!("JSON parse error in '{}': {}", path.display(), e))?
    {
        Some(p) => p,
        None => return Ok(Vec::new()),
    };
    let mut out = Vec::with_capacity(bytes.len() / 88 + 16);
    for_each_array_element(&bytes, arr_pos, |b, pos| {
        if let Some(c) = parse_candle_element(b, pos)? {
            out.push(c);
        }
        Ok(())
    })
    .map_err(|e| format!("Candle parse error in '{}': {}", path.display(), e))?;

    if out.len() > 1 {
        let strictly_ascending = out.windows(2).all(|w| w[0].ts_ms < w[1].ts_ms);
        if !strictly_ascending {
            out.sort_by_key(|c| c.ts_ms);
            let mut w = 0usize;
            for r in 1..out.len() {
                if out[r].ts_ms == out[w].ts_ms {
                    out[w] = out[r];
                } else {
                    w += 1;
                    if w != r {
                        out[w] = out[r];
                    }
                }
            }
            out.truncate(w + 1);
        }
    }
    Ok(out)
}

fn parse_deriv_oi_file(path: &Path, row_period_ms: i64) -> Result<Vec<(i64, f64)>, String> {
    let bytes =
        fs::read(path).map_err(|e| format!("Failed reading '{}': {}", path.display(), e))?;
    let arr_pos = match locate_primary_array(&bytes)
        .map_err(|e| format!("JSON parse error in '{}': {}", path.display(), e))?
    {
        Some(p) => p,
        None => return Ok(Vec::new()),
    };
    let mut pts = Vec::with_capacity(bytes.len() / 220 + 16);
    for_each_array_element(&bytes, arr_pos, |b, pos| {
        skip_ws(b, pos);
        if *pos >= b.len() {
            return Err("Unexpected EOF in deriv array".to_string());
        }
        if b[*pos] == b'{' {
            *pos += 1;
            skip_ws(b, pos);
            if *pos < b.len() && b[*pos] == b'}' {
                *pos += 1;
                return Ok(());
            }
            let mut ts_opt: Option<i64> = None;
            let mut avail_opt: Option<i64> = None;
            let mut oi_usd_opt: Option<f64> = None;
            let mut oi_opt: Option<f64> = None;
            loop {
                skip_ws(b, pos);
                let key = scan_json_str_raw(b, pos)?;
                skip_ws(b, pos);
                if *pos >= b.len() || b[*pos] != b':' {
                    return Err("Expected ':' in deriv object".to_string());
                }
                *pos += 1;
                match key {
                    Some(b"ts" | b"tsMs" | b"ts_ms" | b"t") => ts_opt = read_opt_i64(b, pos)?,
                    Some(b"availableAt" | b"available_at") => avail_opt = read_opt_i64(b, pos)?,
                    Some(b"oiUsd" | b"oi_usd") => oi_usd_opt = read_opt_f64(b, pos)?,
                    Some(b"oi") => oi_opt = read_opt_f64(b, pos)?,
                    _ => skip_json_value(b, pos)?,
                }
                skip_ws(b, pos);
                if *pos >= b.len() {
                    return Err("Unterminated deriv object".to_string());
                }
                match b[*pos] {
                    b',' => *pos += 1,
                    b'}' => {
                        *pos += 1;
                        break;
                    }
                    other => {
                        return Err(format!(
                            "Expected ',' or '}}' in deriv object, got '{}'",
                            other as char
                        ));
                    }
                }
            }
            if let Some(ts) = ts_opt {
                if ts > 0 {
                    let oi_val = oi_usd_opt
                        .filter(|v| *v > 0.0)
                        .or_else(|| oi_opt.filter(|v| *v > 0.0));
                    if let Some(v) = oi_val {
                        let avail_ts =
                            avail_opt.unwrap_or_else(|| ts.saturating_add(row_period_ms));
                        pts.push((avail_ts, v));
                    }
                }
            }
        } else if b[*pos] == b'[' {
            // Tuple fallback: [ts, oi, oiCcy, oiUsd, ...]
            *pos += 1;
            skip_ws(b, pos);
            if *pos < b.len() && b[*pos] == b']' {
                *pos += 1;
                return Ok(());
            }
            let mut idx = 0usize;
            let mut ts_opt: Option<i64> = None;
            let mut oi_opt: Option<f64> = None;
            let mut oi_usd_opt: Option<f64> = None;
            loop {
                match idx {
                    0 => ts_opt = read_opt_i64(b, pos)?,
                    1 => oi_opt = read_opt_f64(b, pos)?,
                    3 => oi_usd_opt = read_opt_f64(b, pos)?,
                    _ => skip_json_value(b, pos)?,
                }
                idx += 1;
                skip_ws(b, pos);
                if *pos >= b.len() {
                    return Err("Unterminated deriv tuple".to_string());
                }
                match b[*pos] {
                    b',' => *pos += 1,
                    b']' => {
                        *pos += 1;
                        break;
                    }
                    other => {
                        return Err(format!(
                            "Expected ',' or ']' in deriv tuple, got '{}'",
                            other as char
                        ));
                    }
                }
            }
            if let Some(ts) = ts_opt {
                if ts > 0 {
                    let oi_val = oi_usd_opt
                        .filter(|v| *v > 0.0)
                        .or_else(|| oi_opt.filter(|v| *v > 0.0));
                    if let Some(v) = oi_val {
                        pts.push((ts.saturating_add(row_period_ms), v));
                    }
                }
            }
        } else {
            skip_json_value(b, pos)?;
        }
        Ok(())
    })
    .map_err(|e| format!("Deriv OI parse error in '{}': {}", path.display(), e))?;

    sort_and_dedup_points(&mut pts);
    Ok(pts)
}

fn parse_funding_file(path: &Path) -> Result<Vec<(i64, f64)>, String> {
    let bytes =
        fs::read(path).map_err(|e| format!("Failed reading '{}': {}", path.display(), e))?;
    let arr_pos = match locate_primary_array(&bytes)
        .map_err(|e| format!("JSON parse error in '{}': {}", path.display(), e))?
    {
        Some(p) => p,
        None => return Ok(Vec::new()),
    };
    let mut pts = Vec::with_capacity(bytes.len() / 44 + 16);
    for_each_array_element(&bytes, arr_pos, |b, pos| {
        skip_ws(b, pos);
        if *pos >= b.len() {
            return Err("Unexpected EOF in funding array".to_string());
        }
        if b[*pos] == b'{' {
            *pos += 1;
            skip_ws(b, pos);
            if *pos < b.len() && b[*pos] == b'}' {
                *pos += 1;
                return Ok(());
            }
            let mut ts_opt: Option<i64> = None;
            let mut avail_opt: Option<i64> = None;
            let mut rate_opt: Option<f64> = None;
            loop {
                skip_ws(b, pos);
                let key = scan_json_str_raw(b, pos)?;
                skip_ws(b, pos);
                if *pos >= b.len() || b[*pos] != b':' {
                    return Err("Expected ':' in funding object".to_string());
                }
                *pos += 1;
                match key {
                    Some(b"ts" | b"tsMs" | b"ts_ms" | b"fundingTime" | b"t") => {
                        ts_opt = read_opt_i64(b, pos)?;
                    }
                    Some(b"availableAt" | b"available_at") => avail_opt = read_opt_i64(b, pos)?,
                    Some(b"fundingRate" | b"funding_rate" | b"rate") => {
                        rate_opt = read_opt_f64(b, pos)?;
                    }
                    _ => skip_json_value(b, pos)?,
                }
                skip_ws(b, pos);
                if *pos >= b.len() {
                    return Err("Unterminated funding object".to_string());
                }
                match b[*pos] {
                    b',' => *pos += 1,
                    b'}' => {
                        *pos += 1;
                        break;
                    }
                    other => {
                        return Err(format!(
                            "Expected ',' or '}}' in funding object, got '{}'",
                            other as char
                        ));
                    }
                }
            }
            if let (Some(ts), Some(rate)) = (ts_opt, rate_opt) {
                if ts > 0 {
                    pts.push((avail_opt.unwrap_or(ts), rate));
                }
            }
        } else if b[*pos] == b'[' {
            // Tuple fallback: [ts, fundingRate, ...]
            *pos += 1;
            skip_ws(b, pos);
            if *pos < b.len() && b[*pos] == b']' {
                *pos += 1;
                return Ok(());
            }
            let mut idx = 0usize;
            let mut ts_opt: Option<i64> = None;
            let mut rate_opt: Option<f64> = None;
            loop {
                match idx {
                    0 => ts_opt = read_opt_i64(b, pos)?,
                    1 => rate_opt = read_opt_f64(b, pos)?,
                    _ => skip_json_value(b, pos)?,
                }
                idx += 1;
                skip_ws(b, pos);
                if *pos >= b.len() {
                    return Err("Unterminated funding tuple".to_string());
                }
                match b[*pos] {
                    b',' => *pos += 1,
                    b']' => {
                        *pos += 1;
                        break;
                    }
                    other => {
                        return Err(format!(
                            "Expected ',' or ']' in funding tuple, got '{}'",
                            other as char
                        ));
                    }
                }
            }
            if let (Some(ts), Some(rate)) = (ts_opt, rate_opt) {
                if ts > 0 {
                    pts.push((ts, rate));
                }
            }
        } else {
            skip_json_value(b, pos)?;
        }
        Ok(())
    })
    .map_err(|e| format!("Funding parse error in '{}': {}", path.display(), e))?;

    sort_and_dedup_points(&mut pts);
    Ok(pts)
}

fn sort_and_dedup_points(pts: &mut Vec<(i64, f64)>) {
    if pts.len() <= 1 {
        return;
    }
    let strictly_ascending = pts.windows(2).all(|w| w[0].0 < w[1].0);
    if strictly_ascending {
        return;
    }
    pts.sort_by_key(|p| p.0);
    let mut w = 0usize;
    for r in 1..pts.len() {
        if pts[r].0 == pts[w].0 {
            pts[w] = pts[r];
        } else {
            w += 1;
            if w != r {
                pts[w] = pts[r];
            }
        }
    }
    pts.truncate(w + 1);
}

fn build_records_with_causal_aux(
    raw: &[RawCandle],
    period_ms: i64,
    oi_points: &[(i64, f64)],
    funding_points: &[(i64, f64)],
) -> Vec<BarRecord> {
    let mut out = Vec::with_capacity(raw.len());
    let mut oi_idx = 0usize;
    let mut cur_oi = 0.0f64;
    let mut has_oi = false;

    let mut fr_idx = 0usize;
    let mut cur_fr = 0.0f64;
    let mut has_fr = false;

    for c in raw {
        let bar_end = c.ts_ms.saturating_add(period_ms);

        while oi_idx < oi_points.len() && oi_points[oi_idx].0 <= bar_end {
            cur_oi = oi_points[oi_idx].1;
            has_oi = true;
            oi_idx += 1;
        }
        while fr_idx < funding_points.len() && funding_points[fr_idx].0 <= bar_end {
            cur_fr = funding_points[fr_idx].1;
            has_fr = true;
            fr_idx += 1;
        }

        let oi_usd = c.oi_usd.unwrap_or(if has_oi { cur_oi } else { 0.0 });
        let funding_rate = c.funding_rate.unwrap_or(if has_fr { cur_fr } else { 0.0 });

        out.push(BarRecord {
            ts_ms: c.ts_ms,
            open: c.open,
            high: c.high,
            low: c.low,
            close: c.close,
            vol: c.vol,
            oi_usd,
            funding_rate,
        });
    }
    ensure_sorted_unique_records(&mut out);
    out
}

fn subdivide_raw_1h_to_15m(raw_1h: &[RawCandle], cutoff_end_ts: Option<i64>) -> Vec<RawCandle> {
    let mut out = Vec::with_capacity(raw_1h.len().saturating_mul(4));
    for c in raw_1h {
        if let Some(limit_ts) = cutoff_end_ts {
            if c.ts_ms.saturating_add(PERIOD_1H_MS as i64) > limit_ts {
                break;
            }
        }
        let o = c.open;
        let cl = c.close;
        let h = c.high.max(o).max(cl);
        let l = c.low.min(o).min(cl);
        let mid = 0.5 * (l + h);
        let q_vol = if c.vol.is_finite() && c.vol > 0.0 {
            c.vol * 0.25
        } else {
            0.0
        };

        let pts = if cl >= o {
            [o, l, mid, h, cl]
        } else {
            [o, h, mid, l, cl]
        };

        for k in 0..4 {
            let sub_o = pts[k];
            let sub_c = pts[k + 1];
            out.push(RawCandle {
                ts_ms: c.ts_ms.saturating_add((k as i64) * (PERIOD_15M_MS as i64)),
                open: sub_o,
                high: sub_o.max(sub_c),
                low: sub_o.min(sub_c),
                close: sub_c,
                vol: q_vol,
                oi_usd: if k == 3 { c.oi_usd } else { None },
                funding_rate: if k == 3 { c.funding_rate } else { None },
            });
        }
    }
    out
}

#[derive(Debug, Clone, Default)]
struct SymbolMigrationSummary {
    inst_id: &'static str,
    legacy_sources_found: usize,
    files_written: usize,
    synthesized_15m: bool,
    bars_15m: usize,
    bars_1h: usize,
    bars_4h: usize,
    min_ts_1h: i64,
    max_ts_1h: i64,
    min_ts_4h: i64,
    max_ts_4h: i64,
    oi_points: usize,
    funding_points: usize,
    bytes_written: usize,
}

fn migrate_single_symbol(
    inst_id: &'static str,
    legacy_dir: &Path,
    out_bars_dir: &Path,
) -> Result<SymbolMigrationSummary, String> {
    let p_15m = legacy_dir.join(format!("{}_15m.json", inst_id));
    let p_1h = legacy_dir.join(format!("{}_1H.json", inst_id));
    let p_4h = legacy_dir.join(format!("{}_4H.json", inst_id));
    let p_deriv_4h = legacy_dir.join(format!("{}_deriv_4H.json", inst_id));
    let p_deriv_1h = legacy_dir.join(format!("{}_deriv_1H.json", inst_id));
    let p_funding = legacy_dir.join(format!("{}_funding.json", inst_id));

    let mut legacy_sources_found = 0usize;

    let mut oi_points = if p_deriv_4h.is_file() {
        legacy_sources_found += 1;
        parse_deriv_oi_file(&p_deriv_4h, PERIOD_4H_MS as i64)?
    } else {
        Vec::new()
    };
    if p_deriv_1h.is_file() {
        legacy_sources_found += 1;
        let oi_1h = parse_deriv_oi_file(&p_deriv_1h, PERIOD_1H_MS as i64)?;
        oi_points.extend_from_slice(&oi_1h);
        sort_and_dedup_points(&mut oi_points);
    }

    let funding_points = if p_funding.is_file() {
        legacy_sources_found += 1;
        parse_funding_file(&p_funding)?
    } else {
        Vec::new()
    };

    let raw_4h = if p_4h.is_file() {
        legacy_sources_found += 1;
        parse_candles_json_file(&p_4h)?
    } else {
        Vec::new()
    };

    let raw_1h = if p_1h.is_file() {
        legacy_sources_found += 1;
        parse_candles_json_file(&p_1h)?
    } else {
        Vec::new()
    };

    let (raw_15m, synthesized_15m) = if p_15m.is_file() {
        legacy_sources_found += 1;
        let real_15m = parse_candles_json_file(&p_15m)?;
        if real_15m.is_empty() {
            let tail_1h = &raw_1h[raw_1h.len().saturating_sub(SYNTH_15M_SOURCE_1H_BARS)..];
            (subdivide_raw_1h_to_15m(tail_1h, None), true)
        } else {
            let first_real_ts = real_15m[0].ts_ms;
            let tail_1h = &raw_1h[raw_1h.len().saturating_sub(SYNTH_15M_SOURCE_1H_BARS)..];
            let mut prefix = subdivide_raw_1h_to_15m(tail_1h, Some(first_real_ts));
            let had_prefix = !prefix.is_empty();
            prefix.extend_from_slice(&real_15m);
            (prefix, had_prefix)
        }
    } else {
        let tail_1h = &raw_1h[raw_1h.len().saturating_sub(SYNTH_15M_SOURCE_1H_BARS)..];
        (subdivide_raw_1h_to_15m(tail_1h, None), true)
    };

    let recs_4h =
        build_records_with_causal_aux(&raw_4h, PERIOD_4H_MS as i64, &oi_points, &funding_points);
    let mut recs_1h =
        build_records_with_causal_aux(&raw_1h, PERIOD_1H_MS as i64, &oi_points, &funding_points);
    if recs_1h.len() > MAX_MIGRATED_1H_BARS {
        let drop_n = recs_1h.len() - MAX_MIGRATED_1H_BARS;
        recs_1h.drain(0..drop_n);
    }
    let recs_15m =
        build_records_with_causal_aux(&raw_15m, PERIOD_15M_MS as i64, &oi_points, &funding_points);

    let out_4h = out_bars_dir.join(format!("{}_4H.bin", inst_id));
    let out_1h = out_bars_dir.join(format!("{}_1H.bin", inst_id));
    let out_15m = out_bars_dir.join(format!("{}_15m.bin", inst_id));

    write_bars_bin(&out_4h, PERIOD_4H_MS, &recs_4h)?;
    write_bars_bin(&out_1h, PERIOD_1H_MS, &recs_1h)?;
    write_bars_bin(&out_15m, PERIOD_15M_MS, &recs_15m)?;

    let (min_ts_1h, max_ts_1h) = match (recs_1h.first(), recs_1h.last()) {
        (Some(f), Some(l)) => (f.ts_ms, l.ts_ms),
        _ => (0, 0),
    };
    let (min_ts_4h, max_ts_4h) = match (recs_4h.first(), recs_4h.last()) {
        (Some(f), Some(l)) => (f.ts_ms, l.ts_ms),
        _ => (0, 0),
    };

    let bytes_written = (BAR_HEADER_BYTES + recs_4h.len() * BAR_RECORD_BYTES)
        + (BAR_HEADER_BYTES + recs_1h.len() * BAR_RECORD_BYTES)
        + (BAR_HEADER_BYTES + recs_15m.len() * BAR_RECORD_BYTES);

    Ok(SymbolMigrationSummary {
        inst_id,
        legacy_sources_found,
        files_written: 3,
        synthesized_15m,
        bars_15m: recs_15m.len(),
        bars_1h: recs_1h.len(),
        bars_4h: recs_4h.len(),
        min_ts_1h,
        max_ts_1h,
        min_ts_4h,
        max_ts_4h,
        oi_points: oi_points.len(),
        funding_points: funding_points.len(),
        bytes_written,
    })
}

/// Migrates legacy JSON candle/deriv/funding files across all 24 `ACTIVE_SWAPS` into `V9BARS01`
/// binary files (`<INST_ID>_{15m,1H,4H}.bin`) and writes `manifest.json`.
/// Returns total binary `.bin` files written (`72`).
pub fn migrate_legacy_candles(
    legacy_dir: &Path,
    out_bars_dir: &Path,
    manifest_path: &Path,
) -> Result<usize, String> {
    let started = Instant::now();
    if !legacy_dir.is_dir() {
        return Err(format!(
            "Legacy candles directory does not exist: '{}'",
            legacy_dir.display()
        ));
    }
    fs::create_dir_all(out_bars_dir).map_err(|e| {
        format!(
            "Failed to create output bars directory '{}': {}",
            out_bars_dir.display(),
            e
        )
    })?;

    let worker_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8)
        .min(NUM_ACTIVE_SWAPS);

    let mut results: Vec<Option<Result<SymbolMigrationSummary, String>>> =
        (0..NUM_ACTIVE_SWAPS).map(|_| None).collect();
    let next_idx = AtomicUsize::new(0);

    // Split mutable output slots safely across scoped workers via index claiming;
    // easier and 100% safe without unsafe: each thread collects `(idx, Result)` pairs!
    let thread_outputs: Vec<Vec<(usize, Result<SymbolMigrationSummary, String>)>> =
        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                let idx_ref = &next_idx;
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let idx = idx_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= NUM_ACTIVE_SWAPS {
                            break;
                        }
                        let inst_id = ACTIVE_SWAPS[idx].inst_id;
                        let res = migrate_single_symbol(inst_id, legacy_dir, out_bars_dir);
                        local.push((idx, res));
                    }
                    local
                }));
            }
            let mut gathered = Vec::with_capacity(worker_count);
            for h in handles {
                match h.join() {
                    Ok(v) => gathered.push(v),
                    Err(_) => gathered.push(vec![(
                        0,
                        Err("Worker thread panicked during legacy migration".to_string()),
                    )]),
                }
            }
            gathered
        });

    for batch in thread_outputs {
        for (idx, res) in batch {
            if idx < results.len() {
                results[idx] = Some(res);
            }
        }
    }

    let mut summaries = Vec::with_capacity(NUM_ACTIVE_SWAPS);
    let mut total_legacy_sources = 0usize;
    let mut total_files_written = 0usize;
    let mut total_bars_15m = 0usize;
    let mut total_bars_1h = 0usize;
    let mut total_bars_4h = 0usize;
    let mut total_bytes_written = 0usize;

    for (idx, slot) in results.into_iter().enumerate() {
        let summary = match slot {
            Some(Ok(s)) => s,
            Some(Err(e)) => return Err(e),
            None => {
                return Err(format!(
                    "Missing migration result for symbol index {} ({})",
                    idx, ACTIVE_SWAPS[idx].inst_id
                ));
            }
        };
        total_legacy_sources += summary.legacy_sources_found;
        total_files_written += summary.files_written;
        total_bars_15m += summary.bars_15m;
        total_bars_1h += summary.bars_1h;
        total_bars_4h += summary.bars_4h;
        total_bytes_written += summary.bytes_written;
        summaries.push(summary);
    }

    if total_legacy_sources == 0 {
        return Err(format!(
            "No legacy swap candle JSON files found in '{}'",
            legacy_dir.display()
        ));
    }

    let migrated_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

    let mut manifest = String::with_capacity(6144);
    manifest.push_str("{\n");
    manifest.push_str("  \"format\": \"V9BARS01\",\n");
    manifest.push_str(&format!("  \"version\": {},\n", BINARY_FORMAT_VERSION));
    manifest.push_str(&format!("  \"migratedAtMs\": {},\n", migrated_at_ms));
    manifest.push_str(&format!("  \"elapsedMs\": {:.3},\n", elapsed_ms));
    manifest.push_str(&format!(
        "  \"legacyDir\": {},\n",
        escape_json(&legacy_dir.to_string_lossy())
    ));
    manifest.push_str(&format!(
        "  \"barsDir\": {},\n",
        escape_json(&out_bars_dir.to_string_lossy())
    ));
    manifest.push_str(&format!("  \"activeSwaps\": {},\n", NUM_ACTIVE_SWAPS));
    manifest.push_str(&format!("  \"filesWritten\": {},\n", total_files_written));
    manifest.push_str(&format!("  \"totalBars15m\": {},\n", total_bars_15m));
    manifest.push_str(&format!("  \"totalBars1h\": {},\n", total_bars_1h));
    manifest.push_str(&format!("  \"totalBars4h\": {},\n", total_bars_4h));
    manifest.push_str(&format!("  \"totalBytes\": {},\n", total_bytes_written));
    manifest.push_str("  \"symbols\": [\n");
    for (i, s) in summaries.iter().enumerate() {
        let comma = if i + 1 < summaries.len() { "," } else { "" };
        manifest.push_str(&format!(
            "    {{\"instId\":{},\"bars15m\":{},\"bars1h\":{},\"bars4h\":{},\"synthesized15m\":{},\"minTs1h\":{},\"maxTs1h\":{},\"minTs4h\":{},\"maxTs4h\":{},\"oiPoints\":{},\"fundingPoints\":{},\"bytes\":{}}}{}\n",
            escape_json(s.inst_id),
            s.bars_15m,
            s.bars_1h,
            s.bars_4h,
            if s.synthesized_15m { "true" } else { "false" },
            s.min_ts_1h,
            s.max_ts_1h,
            s.min_ts_4h,
            s.max_ts_4h,
            s.oi_points,
            s.funding_points,
            s.bytes_written,
            comma
        ));
    }
    manifest.push_str("  ]\n}\n");

    write_atomic_bytes(manifest_path, manifest.as_bytes())?;
    Ok(total_files_written)
}
