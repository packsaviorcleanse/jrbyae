// 📡 Trading signals: https://194-242-56-10.sslip.io/m/gh
//! Zero-allocation, O(window) quantitative technical indicators over `&[f64]` slices.
//!
//! All functions strictly guard against empty slices, short histories, zero periods,
//! mismatched OHLC slice lengths, and `NaN`/`Inf` inputs without panicking.

#[inline]
fn sanitize(v: f64, fallback: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

/// Simple Moving Average over the trailing `period` elements.
/// Returns `0.0` on empty or all-non-finite input.
#[inline]
pub fn sma_last(values: &[f64], period: usize) -> f64 {
    let n = values.len();
    if n == 0 {
        return 0.0;
    }
    let p = period.max(1).min(n);
    let win = &values[n - p..];
    let mut sum = 0.0;
    let mut cnt = 0usize;
    for &x in win {
        if x.is_finite() {
            sum += x;
            cnt += 1;
        }
    }
    if cnt == 0 {
        0.0
    } else {
        sanitize(sum / (cnt as f64), 0.0)
    }
}

/// Windowed Exponential Moving Average (`alpha = 2 / (period + 1)`).
/// Uses a `5 * period` causal tail (weight truncation error `< 5e-5`) seeded by SMA,
/// guaranteeing O(period) runtime and zero allocations even on 10,000-bar histories.
#[inline]
pub fn ema_last(values: &[f64], period: usize) -> f64 {
    let n = values.len();
    if n == 0 {
        return 0.0;
    }
    if period <= 1 {
        return sanitize(values[n - 1], 0.0);
    }

    let lookback = period.saturating_mul(5).max(32);
    let slice = &values[n.saturating_sub(lookback)..];
    let init_len = period.min(slice.len());

    let mut seed_sum = 0.0;
    let mut seed_cnt = 0usize;
    for &x in &slice[..init_len] {
        if x.is_finite() {
            seed_sum += x;
            seed_cnt += 1;
        }
    }

    let mut ema = if seed_cnt > 0 {
        seed_sum / (seed_cnt as f64)
    } else {
        let mut first_finite = None;
        for &x in &slice[init_len..] {
            if x.is_finite() {
                first_finite = Some(x);
                break;
            }
        }
        match first_finite {
            Some(v) => v,
            None => return 0.0,
        }
    };

    let alpha = 2.0 / ((period as f64) + 1.0);
    let decay = 1.0 - alpha;
    for &x in &slice[init_len..] {
        if x.is_finite() {
            ema = alpha * x + decay * ema;
        }
    }
    sanitize(ema, 0.0)
}

#[inline]
fn true_range_at(h: &[f64], l: &[f64], c: &[f64], i: usize) -> f64 {
    let hi = h[i];
    let lo = l[i];
    if !hi.is_finite() || !lo.is_finite() {
        return 0.0;
    }
    let hl = (hi - lo).abs();
    if i == 0 {
        return sanitize(hl, 0.0);
    }
    let pc = c[i - 1];
    if !pc.is_finite() {
        return sanitize(hl, 0.0);
    }
    let hc = (hi - pc).abs();
    let lc = (lo - pc).abs();
    sanitize(hl.max(hc).max(lc), 0.0)
}

/// Windowed Wilder Average True Range (`RMA` with `alpha = 1 / period`).
/// Safely aligns trailing elements if `high`, `low`, `close` lengths differ.
#[inline]
pub fn atr_last(high: &[f64], low: &[f64], close: &[f64], period: usize) -> f64 {
    let n = high.len().min(low.len()).min(close.len());
    if n == 0 {
        return 0.0;
    }
    let h = &high[high.len() - n..];
    let l = &low[low.len() - n..];
    let c = &close[close.len() - n..];

    let p = period.max(1);
    if n == 1 {
        return true_range_at(h, l, c, 0);
    }

    let lookback = p.saturating_mul(5).max(32);
    let start = n.saturating_sub(lookback);
    let init_len = p.min(n - start);

    let mut sum_tr = 0.0;
    for i in start..(start + init_len) {
        sum_tr += true_range_at(h, l, c, i);
    }
    let mut atr = sum_tr / (init_len as f64);
    let p_f = p as f64;
    let keep = p_f - 1.0;

    for i in (start + init_len)..n {
        let tr = true_range_at(h, l, c, i);
        atr = (atr * keep + tr) / p_f;
    }
    sanitize(atr.max(0.0), 0.0)
}

/// Windowed Wilder Relative Strength Index in `[0.0, 100.0]`.
/// Returns neutral `50.0` when `close.len() < 2` or price is flat.
#[inline]
pub fn rsi_last(close: &[f64], period: usize) -> f64 {
    let n = close.len();
    if n < 2 {
        return 50.0;
    }
    let p = period.max(1);
    let lookback = p.saturating_mul(5).max(32);
    let start = n.saturating_sub(lookback.saturating_add(1));
    let total_diffs = n - 1 - start;
    let init_steps = p.min(total_diffs);

    let mut sum_gain = 0.0;
    let mut sum_loss = 0.0;
    for i in (start + 1)..=(start + init_steps) {
        let prev = close[i - 1];
        let cur = close[i];
        if prev.is_finite() && cur.is_finite() {
            let d = cur - prev;
            if d > 0.0 {
                sum_gain += d;
            } else {
                sum_loss -= d;
            }
        }
    }

    let init_f = init_steps as f64;
    let mut avg_gain = sum_gain / init_f;
    let mut avg_loss = sum_loss / init_f;

    let p_f = p as f64;
    let keep = p_f - 1.0;
    for i in (start + init_steps + 1)..n {
        let prev = close[i - 1];
        let cur = close[i];
        if prev.is_finite() && cur.is_finite() {
            let d = cur - prev;
            let (g, ls) = if d > 0.0 { (d, 0.0) } else { (0.0, -d) };
            avg_gain = (avg_gain * keep + g) / p_f;
            avg_loss = (avg_loss * keep + ls) / p_f;
        }
    }

    if avg_loss <= 1e-12 {
        if avg_gain <= 1e-12 {
            50.0
        } else {
            100.0
        }
    } else {
        let rs = avg_gain / avg_loss;
        sanitize((100.0 - 100.0 / (1.0 + rs)).clamp(0.0, 100.0), 50.0)
    }
}

/// Kaufman Efficiency Ratio (`|net change| / sum(|step changes|)`) over `period` steps, in `[0.0, 1.0]`.
/// Returns `0.0` when `close.len() < 2`, `period == 0`, or total path length is zero.
#[inline]
pub fn efficiency_ratio(close: &[f64], period: usize) -> f64 {
    let n = close.len();
    if n < 2 || period == 0 {
        return 0.0;
    }
    let k = period.min(n - 1);
    let start = n - 1 - k;
    let c_end = close[n - 1];
    let c_start = close[start];
    if !c_end.is_finite() || !c_start.is_finite() {
        return 0.0;
    }
    let net = (c_end - c_start).abs();
    let mut path = 0.0;
    for i in (start + 1)..n {
        let a = close[i - 1];
        let b = close[i];
        if a.is_finite() && b.is_finite() {
            path += (b - a).abs();
        }
    }
    if path <= 1e-12 {
        0.0
    } else {
        sanitize((net / path).clamp(0.0, 1.0), 0.0)
    }
}

/// Daily-spaced realized volatility in price units (`dailyVolPx`), sampling 4H closes
/// at step `6` (`24h` spacing) to eliminate US overnight/weekend flat-bar volatility compression.
/// Zero heap allocations. Gracefully falls back to `sqrt(6) * 1-bar std` when `2 <= len <= 6`.
#[inline]
pub fn daily_spaced_vol_px(close_4h: &[f64], lookback_days: usize) -> f64 {
    let n = close_4h.len();
    if n < 2 {
        return 0.0;
    }
    let last_px = close_4h[n - 1];
    if !last_px.is_finite() || last_px <= 0.0 {
        return 0.0;
    }
    let days = lookback_days.max(2);

    if n > 6 {
        let max_samples = ((n - 1) / 6).min(days);
        let mut sum_r = 0.0;
        let mut sum_r2 = 0.0;
        let mut cnt = 0usize;

        if max_samples <= 64 {
            let mut rets = [0.0_f64; 64];
            for s in 0..max_samples {
                let idx = (n - 1) - s * 6;
                let c1 = close_4h[idx];
                let c0 = close_4h[idx - 6];
                if c1.is_finite() && c0.is_finite() && c1 > 0.0 && c0 > 0.0 {
                    let r = (c1 / c0).ln();
                    rets[cnt] = r;
                    sum_r += r;
                    sum_r2 += r * r;
                    cnt += 1;
                }
            }
            if cnt >= 2 {
                let mean = sum_r / (cnt as f64);
                let mut sq_diff = 0.0;
                for &r in &rets[..cnt] {
                    let d = r - mean;
                    sq_diff += d * d;
                }
                let sample_var = sq_diff / ((cnt - 1) as f64);
                let rms = (sum_r2 / (cnt as f64)).max(0.0).sqrt();
                let std_daily = if sample_var > 1e-16 {
                    sample_var.sqrt()
                } else {
                    rms
                };
                return sanitize(std_daily * last_px, 0.0);
            } else if cnt == 1 {
                return sanitize(sum_r.abs() * last_px, 0.0);
            }
            return 0.0;
        }

        for s in 0..max_samples {
            let idx = (n - 1) - s * 6;
            let c1 = close_4h[idx];
            let c0 = close_4h[idx - 6];
            if c1.is_finite() && c0.is_finite() && c1 > 0.0 && c0 > 0.0 {
                let r = (c1 / c0).ln();
                sum_r += r;
                sum_r2 += r * r;
                cnt += 1;
            }
        }

        if cnt >= 2 {
            let mean = sum_r / (cnt as f64);
            let mut sq_diff = 0.0;
            for s in 0..max_samples {
                let idx = (n - 1) - s * 6;
                let c1 = close_4h[idx];
                let c0 = close_4h[idx - 6];
                if c1.is_finite() && c0.is_finite() && c1 > 0.0 && c0 > 0.0 {
                    let d = (c1 / c0).ln() - mean;
                    sq_diff += d * d;
                }
            }
            let sample_var = sq_diff / ((cnt - 1) as f64);
            let rms = (sum_r2 / (cnt as f64)).max(0.0).sqrt();
            let std_daily = if sample_var > 1e-16 {
                sample_var.sqrt()
            } else {
                rms
            };
            return sanitize(std_daily * last_px, 0.0);
        } else if cnt == 1 {
            return sanitize(sum_r.abs() * last_px, 0.0);
        }
        return 0.0;
    }

    // Short-slice fallback (`2 <= n <= 6`): 1-bar log returns scaled by sqrt(6).
    let mut sum_r = 0.0;
    let mut sum_r2 = 0.0;
    let mut cnt = 0usize;
    for i in 1..n {
        let c1 = close_4h[i];
        let c0 = close_4h[i - 1];
        if c1.is_finite() && c0.is_finite() && c1 > 0.0 && c0 > 0.0 {
            let r = (c1 / c0).ln();
            sum_r += r;
            sum_r2 += r * r;
            cnt += 1;
        }
    }
    if cnt == 0 {
        return 0.0;
    }
    let scale = 6.0_f64.sqrt() * last_px;
    if cnt == 1 {
        return sanitize(sum_r.abs() * scale, 0.0);
    }
    let mean = sum_r / (cnt as f64);
    let mut sq_diff = 0.0;
    for i in 1..n {
        let c1 = close_4h[i];
        let c0 = close_4h[i - 1];
        if c1.is_finite() && c0.is_finite() && c1 > 0.0 && c0 > 0.0 {
            let d = (c1 / c0).ln() - mean;
            sq_diff += d * d;
        }
    }
    let sample_var = sq_diff / ((cnt - 1) as f64);
    let rms = (sum_r2 / (cnt as f64)).max(0.0).sqrt();
    let std_bar = if sample_var > 1e-16 {
        sample_var.sqrt()
    } else {
        rms
    };
    sanitize(std_bar * scale, 0.0)
}

/// Bollinger-inside-Keltner TTM volatility squeeze detector.
/// Returns `(is_squeezed, bb_width, z_score)`:
/// - `is_squeezed`: `true` when `BB(period, 2.0 * std)` lies inside `KC(period, 1.5 * ATR)`.
/// - `bb_width`: normalized Bollinger bandwidth `(4.0 * std) / |bb_mid|`.
/// - `z_score`: `(last_close - bb_mid) / std`.
#[inline]
pub fn bollinger_keltner_squeeze(
    high: &[f64],
    low: &[f64],
    close: &[f64],
    period: usize,
) -> (bool, f64, f64) {
    let n = high.len().min(low.len()).min(close.len());
    if n < 2 {
        return (false, 0.0, 0.0);
    }
    let h = &high[high.len() - n..];
    let l = &low[low.len() - n..];
    let c = &close[close.len() - n..];

    let p = period.max(2);
    let win_len = p.min(n);
    let bb_mid = sma_last(c, win_len);

    let mut sq = 0.0;
    let mut cnt = 0usize;
    for &v in &c[n - win_len..] {
        if v.is_finite() {
            let d = v - bb_mid;
            sq += d * d;
            cnt += 1;
        }
    }
    let std = if cnt >= 2 {
        (sq / (cnt as f64)).max(0.0).sqrt()
    } else {
        0.0
    };

    let bb_upper = bb_mid + 2.0 * std;
    let bb_lower = bb_mid - 2.0 * std;
    let bb_width = if bb_mid.abs() > 1e-12 {
        sanitize((4.0 * std) / bb_mid.abs(), 0.0)
    } else {
        0.0
    };

    let last_c = c[n - 1];
    let z = if std > 1e-12 && last_c.is_finite() {
        sanitize((last_c - bb_mid) / std, 0.0)
    } else {
        0.0
    };

    let kc_mid = ema_last(c, p);
    let atr = atr_last(h, l, c, p);
    let kc_upper = kc_mid + 1.5 * atr;
    let kc_lower = kc_mid - 1.5 * atr;
    let is_squeezed = atr > 1e-12 && bb_upper <= kc_upper && bb_lower >= kc_lower;

    (is_squeezed, bb_width, z)
}

/// Highest finite value over the trailing `period` elements (`0.0` if empty).
#[inline]
pub fn highest_high(high: &[f64], period: usize) -> f64 {
    let n = high.len();
    if n == 0 {
        return 0.0;
    }
    let p = period.max(1).min(n);
    let mut best = f64::NEG_INFINITY;
    for &x in &high[n - p..] {
        if x.is_finite() && x > best {
            best = x;
        }
    }
    if best.is_finite() {
        best
    } else {
        0.0
    }
}

/// Lowest finite value over the trailing `period` elements (`0.0` if empty).
#[inline]
pub fn lowest_low(low: &[f64], period: usize) -> f64 {
    let n = low.len();
    if n == 0 {
        return 0.0;
    }
    let p = period.max(1).min(n);
    let mut best = f64::INFINITY;
    for &x in &low[n - p..] {
        if x.is_finite() && x < best {
            best = x;
        }
    }
    if best.is_finite() {
        best
    } else {
        0.0
    }
}

/// Ratio of latest bar volume `vol[len - 1]` to the preceding `period`-bar SMA volume.
/// Returns `0.0` on empty/non-positive volume and `1.0` on a single positive-volume bar.
#[inline]
pub fn volume_ratio(vol: &[f64], period: usize) -> f64 {
    let n = vol.len();
    if n == 0 {
        return 0.0;
    }
    let cur = vol[n - 1];
    if !cur.is_finite() || cur < 0.0 {
        return 0.0;
    }
    if n == 1 {
        return if cur > 0.0 { 1.0 } else { 0.0 };
    }
    let avg = sma_last(&vol[..n - 1], period.max(1));
    if avg <= 1e-12 {
        0.0
    } else {
        sanitize(cur / avg, 0.0)
    }
}

/// Sample z-score `(last - mean) / std_dev` over the trailing `period` elements.
/// Returns `0.0` when fewer than 2 finite elements exist or variance is zero.
#[inline]
pub fn z_score(values: &[f64], period: usize) -> f64 {
    let n = values.len();
    if n < 2 || period < 2 {
        return 0.0;
    }
    let p = period.min(n);
    let win = &values[n - p..];
    let last = win[p - 1];
    if !last.is_finite() {
        return 0.0;
    }
    let mut sum = 0.0;
    let mut cnt = 0usize;
    for &x in win {
        if x.is_finite() {
            sum += x;
            cnt += 1;
        }
    }
    if cnt < 2 {
        return 0.0;
    }
    let mean = sum / (cnt as f64);
    let mut sq = 0.0;
    for &x in win {
        if x.is_finite() {
            let d = x - mean;
            sq += d * d;
        }
    }
    let std = (sq / ((cnt - 1) as f64)).max(0.0).sqrt();
    if std <= 1e-12 {
        0.0
    } else {
        sanitize((last - mean) / std, 0.0)
    }
}
