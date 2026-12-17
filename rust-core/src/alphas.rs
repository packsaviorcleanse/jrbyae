//! Multi-horizon, cross-sectional 24-asset opportunity & alpha engine (`AETHER-V10`).
//!
//! Powers all 3 V10 setup archetypes symmetrically across all 24 whitelisted perpetual swaps
//! (`Long` and `Short`) at full strength on `1H + 4H` historical bars, micro-enriched by `15m`
//! bars and live `L2` depth when causally available:
//! - **趋势突破 (`BREAKOUT`)**: `[0] INTRADAY_MOMENTUM` (`1H + 4H` Donchian / range breakout) +
//!   `[2] SQUEEZE_IGNITION` (`1H + 4H` BB/KC & ATR-compression squeeze release + crowd/funding squeeze).
//! - **强势延续 (`CONTINUATION`)**: `[3] TREND_CORE` (multi-speed `4H + 1H` Carver EWMAC + `rs_rank_24`
//!   leadership without arbitrary `chg_24h` caps) + `[1] PULLBACK_RECLAIM` (`4H`-aligned `1H` value
//!   pullback reclaim & high-tight `EMA9` flag continuation).
//! - **超跌/超涨反转 (`REVERSAL`)**: `[4] CLUSTER_RV` (`>= 2.2σ` Bollinger/ATR/vol-normalized capitulation
//!   washout or climax blow-off with confirmed `1H` reclaim/rejection turn & `RSI` hook, plus low-ER
//!   cluster relative-value reversion).
//!
//! Enforces strict zero-lookahead causality (`ts_ms + period_ms <= cutoff_ts_ms`) across bars,
//! cross-sectional `rs_rank_24`, quotes, funding, OI, and sentiment snapshots.

use crate::indicators::{
    atr_last, bollinger_keltner_squeeze, daily_spaced_vol_px, efficiency_ratio, ema_last,
    highest_high, lowest_low, rsi_last, sma_last, volume_ratio, z_score,
};
use crate::storage::MarketStore;
use crate::types::{
    ACTIVE_SWAPS, ALPHA_NAMES, AlphaOutput, AssetFlowIntel, BarSeries, ClusterId, Genome,
    IntelSnapshot, LiveQuote, NUM_ACTIVE_SWAPS, NUM_ALPHAS,
};

const PERIOD_15M_MS: i64 = 900_000;
const PERIOD_1H_MS: i64 = 3_600_000;
const PERIOD_4H_MS: i64 = 14_400_000;
const RV_STEPS: usize = 24;

#[derive(Clone, Copy, Default)]
struct BarView<'a> {
    period_ms: i64,
    ts_ms: &'a [i64],
    open: &'a [f64],
    high: &'a [f64],
    low: &'a [f64],
    close: &'a [f64],
    vol: &'a [f64],
    oi_usd: &'a [f64],
    funding_rate: &'a [f64],
}

impl<'a> BarView<'a> {
    #[inline]
    fn len(&self) -> usize {
        self.close.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.close.is_empty()
    }

    #[inline]
    fn last_close_ts(&self) -> Option<i64> {
        let n = self.ts_ms.len();
        if n == 0 {
            None
        } else {
            Some(self.ts_ms[n - 1].saturating_add(self.period_ms))
        }
    }
}

#[inline]
fn causal_view<'a>(
    series_opt: Option<&'a BarSeries>,
    default_period_ms: i64,
    cutoff_ts_ms: Option<i64>,
) -> BarView<'a> {
    let s = match series_opt {
        Some(v) => v,
        None => return BarView::default(),
    };
    let max_len = s
        .ts_ms
        .len()
        .min(s.open.len())
        .min(s.high.len())
        .min(s.low.len())
        .min(s.close.len())
        .min(s.vol.len())
        .min(s.oi_usd.len())
        .min(s.funding_rate.len());
    if max_len == 0 {
        return BarView::default();
    }
    let period_ms = if s.period_ms > 0 {
        s.period_ms
    } else {
        default_period_ms
    };
    let end = match cutoff_ts_ms {
        None => max_len,
        Some(cutoff) => {
            s.ts_ms[..max_len].partition_point(|&t| t.saturating_add(period_ms) <= cutoff)
        }
    };
    if end == 0 {
        return BarView::default();
    }
    BarView {
        period_ms,
        ts_ms: &s.ts_ms[..end],
        open: &s.open[..end],
        high: &s.high[..end],
        low: &s.low[..end],
        close: &s.close[..end],
        vol: &s.vol[..end],
        oi_usd: &s.oi_usd[..end],
        funding_rate: &s.funding_rate[..end],
    }
}

#[inline]
fn clamp_score(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(-20.0, 20.0)
    } else {
        0.0
    }
}

#[inline]
fn pct_change(cur: f64, reference: f64) -> f64 {
    if cur.is_finite() && reference.is_finite() && cur > 0.0 && reference > 0.0 {
        ((cur - reference) / reference) * 100.0
    } else {
        0.0
    }
}

#[inline]
fn cluster_index(c: ClusterId) -> usize {
    match c {
        ClusterId::CryptoMajor => 0,
        ClusterId::CryptoEquity => 1,
        ClusterId::AiSemi => 2,
        ClusterId::MegaTech => 3,
        ClusterId::UsIndex => 4,
        ClusterId::Metals => 5,
    }
}

#[inline]
fn resolve_quote<'a>(
    quote_opt: &'a Option<LiveQuote>,
    cutoff_ts_ms: Option<i64>,
) -> Option<&'a LiveQuote> {
    let q = quote_opt.as_ref()?;
    if let Some(cutoff) = cutoff_ts_ms {
        if q.ts_ms <= 0 || q.ts_ms > cutoff {
            return None;
        }
    }
    Some(q)
}

#[inline]
fn quote_price(q: &LiveQuote) -> Option<f64> {
    if q.bid1.is_finite() && q.ask1.is_finite() && q.bid1 > 0.0 && q.ask1 >= q.bid1 {
        return Some(0.5 * (q.bid1 + q.ask1));
    }
    if q.last_px.is_finite() && q.last_px > 0.0 {
        return Some(q.last_px);
    }
    if q.mark_px.is_finite() && q.mark_px > 0.0 {
        return Some(q.mark_px);
    }
    None
}

#[inline]
fn compute_l2_imbalance(q: &LiveQuote) -> f64 {
    let d_bid = q.depth5_bid_usd;
    let d_ask = q.depth5_ask_usd;
    if d_bid.is_finite() && d_ask.is_finite() && d_bid >= 0.0 && d_ask >= 0.0 {
        let tot = d_bid + d_ask;
        if tot > 1e-6 {
            return ((d_bid - d_ask) / tot).clamp(-1.0, 1.0);
        }
    }
    let s_bid = q.bid_sz1;
    let s_ask = q.ask_sz1;
    if s_bid.is_finite() && s_ask.is_finite() && s_bid >= 0.0 && s_ask >= 0.0 {
        let tot = s_bid + s_ask;
        if tot > 1e-9 {
            return ((s_bid - s_ask) / tot).clamp(-1.0, 1.0);
        }
    }
    0.0
}

#[inline]
fn resolve_latest_price(
    b15: &BarView<'_>,
    b1h: &BarView<'_>,
    b4h: &BarView<'_>,
    q_opt: Option<&LiveQuote>,
) -> f64 {
    if let Some(q) = q_opt {
        if let Some(px) = quote_price(q) {
            return px;
        }
    }
    let mut best_ts = i64::MIN;
    let mut best_px = 0.0;

    if let Some(ts) = b4h.last_close_ts() {
        let px = b4h.close[b4h.len() - 1];
        if px.is_finite() && px > 0.0 {
            best_ts = ts;
            best_px = px;
        }
    }
    if let Some(ts) = b1h.last_close_ts() {
        let px = b1h.close[b1h.len() - 1];
        if px.is_finite() && px > 0.0 && ts >= best_ts {
            best_ts = ts;
            best_px = px;
        }
    }
    if let Some(ts) = b15.last_close_ts() {
        let px = b15.close[b15.len() - 1];
        if px.is_finite() && px > 0.0 && ts >= best_ts {
            best_px = px;
        }
    }
    best_px
}

#[inline]
fn latest_funding_rate(b1h: &BarView<'_>, b4h: &BarView<'_>, q_opt: Option<&LiveQuote>) -> f64 {
    if let Some(q) = q_opt {
        if q.funding_rate.is_finite() && q.funding_rate.abs() > 1e-12 {
            return q.funding_rate;
        }
    }
    for slice in [b1h.funding_rate, b4h.funding_rate] {
        let n = slice.len();
        let start = n.saturating_sub(8);
        for i in (start..n).rev() {
            let r = slice[i];
            if r.is_finite() && r.abs() > 1e-12 {
                return r;
            }
        }
    }
    0.0
}

#[inline]
fn latest_oi_delta_4h_pct(b4h: &BarView<'_>, b1h: &BarView<'_>) -> f64 {
    if b4h.oi_usd.len() >= 2 {
        let n = b4h.oi_usd.len();
        let cur = b4h.oi_usd[n - 1];
        let prev = b4h.oi_usd[n - 2];
        if cur.is_finite() && prev.is_finite() && cur > 0.0 && prev > 0.0 {
            return ((cur - prev) / prev) * 100.0;
        }
    }
    if b1h.oi_usd.len() >= 5 {
        let n = b1h.oi_usd.len();
        let cur = b1h.oi_usd[n - 1];
        let prev = b1h.oi_usd[n - 5];
        if cur.is_finite() && prev.is_finite() && cur > 0.0 && prev > 0.0 {
            return ((cur - prev) / prev) * 100.0;
        }
    }
    0.0
}

#[inline]
fn is_intel_causally_valid(intel: &IntelSnapshot, cutoff_ts_ms: Option<i64>) -> bool {
    let populated = intel.generated_at_ms > 0
        || (intel.fear_greed > 0.0 && (intel.fear_greed - 50.0).abs() > 1e-6)
        || intel
            .assets
            .iter()
            .any(|a| a.smart_money_long_pct > 0.0 || (a.retail_ls_ratio > 0.0 && (a.retail_ls_ratio - 1.0).abs() > 1e-6));
    if !populated {
        return false;
    }
    if let Some(cutoff) = cutoff_ts_ms {
        if intel.generated_at_ms > 0 {
            // Prevent live/future sentiment snapshots from leaking into historical steps.
            let delta = cutoff - intel.generated_at_ms;
            if delta < -300_000 || delta > 86_400_000 {
                return false;
            }
        } else {
            // Unstamped sentiment snapshot cannot be trusted when an explicit historical cutoff is active.
            return false;
        }
    }
    true
}

#[inline]
fn asset_flow_for_swap(idx: usize, intel: &IntelSnapshot) -> Option<&AssetFlowIntel> {
    match idx {
        0 => Some(&intel.assets[0]),  // BTC
        1 => Some(&intel.assets[1]),  // ETH
        2 => Some(&intel.assets[2]),  // SOL
        3 => Some(&intel.assets[3]),  // DOGE
        10 => Some(&intel.assets[0]), // MSTR inherits BTC flow
        23 => Some(&intel.assets[0]), // COIN inherits BTC flow
        _ => None,
    }
}

#[inline]
fn diurnal_clean_volume_ratio_1h(vol: &[f64]) -> f64 {
    let n = vol.len();
    if n < 2 {
        return volume_ratio(vol, 20);
    }
    let cur = vol[n - 1];
    if !cur.is_finite() || cur <= 0.0 {
        return 0.0;
    }
    // Compare against 72-bar (3 full 24h diurnal cycles) SMA AND same-hour-of-day anchors (24h, 48h, 72h ago)
    // so US cash-session open (09:30 ET) never produces fake 25x..40x spikes against overnight bars!
    let base_72 = volume_ratio(vol, 72.min(n - 1).max(1));
    if n >= 26 {
        let mut sh_sum = 0.0;
        let mut sh_cnt = 0usize;
        for step_days in 1..=4usize {
            let back = step_days * 24;
            if n - 1 >= back {
                let v = vol[n - 1 - back];
                if v.is_finite() && v > 0.0 {
                    sh_sum += v;
                    sh_cnt += 1;
                }
            }
        }
        if sh_cnt > 0 {
            let same_hour_avg = sh_sum / (sh_cnt as f64);
            let sh_ratio = cur / same_hour_avg.max(1e-12);
            // Take the conservative minimum so US morning open must beat BOTH 3-day average AND normal morning volume!
            return base_72.min(sh_ratio).clamp(0.0, 8.0);
        }
    }
    base_72.clamp(0.0, 8.0)
}

#[inline]
fn diurnal_clean_volume_ratio_4h(vol: &[f64]) -> f64 {
    let n = vol.len();
    if n < 2 {
        return volume_ratio(vol, 18);
    }
    let cur = vol[n - 1];
    if !cur.is_finite() || cur <= 0.0 {
        return 0.0;
    }
    // 18 x 4H = 3 full 24h diurnal cycles; also compare against same 4H time-of-day slot (6, 12, 18, 24 bars ago)
    // so US NY cash-session 4H bars never produce fake 15x..25x spikes against overnight 4H bars!
    let base_18 = volume_ratio(vol, 18.min(n - 1).max(1));
    if n >= 8 {
        let mut sh_sum = 0.0;
        let mut sh_cnt = 0usize;
        for step_days in 1..=4usize {
            let back = step_days * 6;
            if n - 1 >= back {
                let v = vol[n - 1 - back];
                if v.is_finite() && v > 0.0 {
                    sh_sum += v;
                    sh_cnt += 1;
                }
            }
        }
        if sh_cnt > 0 {
            let same_slot_avg = sh_sum / (sh_cnt as f64);
            let sh_ratio = cur / same_slot_avg.max(1e-12);
            return base_18.min(sh_ratio).clamp(0.0, 8.0);
        }
    }
    base_18.clamp(0.0, 8.0)
}

#[inline]
fn max_recent_diurnal_vol_ratio_1h(vol: &[f64], lookback_bars: usize) -> f64 {
    let n = vol.len();
    if n < 2 {
        return diurnal_clean_volume_ratio_1h(vol);
    }
    let steps = lookback_bars.max(1).min(n - 1);
    let mut best = 0.0_f64;
    for back in 0..steps {
        let vr = diurnal_clean_volume_ratio_1h(&vol[..n - back]);
        if vr > best {
            best = vr;
        }
    }
    best
}

#[inline]
fn latest_close_loc(b1h: &BarView<'_>, b4h: &BarView<'_>, b15: &BarView<'_>, b15_fresh: bool, cur_px: f64) -> f64 {
    if b1h.len() >= 1 {
        let i = b1h.len() - 1;
        let hi = b1h.high[i].max(cur_px);
        let lo = b1h.low[i].min(cur_px);
        if (hi - lo) > 1e-12 {
            return ((cur_px - lo) / (hi - lo)).clamp(0.0, 1.0);
        }
    }
    if b15_fresh && b15.len() >= 1 {
        let i = b15.len() - 1;
        let hi = b15.high[i].max(cur_px);
        let lo = b15.low[i].min(cur_px);
        if (hi - lo) > 1e-12 {
            return ((cur_px - lo) / (hi - lo)).clamp(0.0, 1.0);
        }
    }
    if b4h.len() >= 1 {
        let i = b4h.len() - 1;
        let hi = b4h.high[i].max(cur_px);
        let lo = b4h.low[i].min(cur_px);
        if (hi - lo) > 1e-12 {
            return ((cur_px - lo) / (hi - lo)).clamp(0.0, 1.0);
        }
    }
    0.5
}

/// Single-pass vectorized EMA bundle on 4H closes (`8, 16, 20, 32, 50, 64, 128`).
#[derive(Clone, Copy, Default)]
struct Ema4hSet {
    valid: bool,
    e8: f64,
    e16: f64,
    e20: f64,
    e32: f64,
    e50: f64,
    e64: f64,
    e128: f64,
}

#[inline]
fn compute_ema4h_set(close: &[f64]) -> Ema4hSet {
    let n = close.len();
    if n < 4 {
        return Ema4hSet::default();
    }
    let slice = &close[n.saturating_sub(512)..];
    let mut seed = 0.0;
    for &x in slice {
        if x.is_finite() {
            seed = x;
            break;
        }
    }
    if seed == 0.0 && !slice.iter().any(|x| x.is_finite()) {
        return Ema4hSet::default();
    }
    const ALPHAS: [f64; 7] = [
        2.0 / 9.0,
        2.0 / 17.0,
        2.0 / 21.0,
        2.0 / 33.0,
        2.0 / 51.0,
        2.0 / 65.0,
        2.0 / 129.0,
    ];
    let mut state = [seed; 7];
    for &x in slice {
        if x.is_finite() {
            for k in 0..7 {
                state[k] += ALPHAS[k] * (x - state[k]);
            }
        }
    }
    Ema4hSet {
        valid: true,
        e8: state[0],
        e16: state[1],
        e20: state[2],
        e32: state[3],
        e50: state[4],
        e64: state[5],
        e128: state[6],
    }
}

/// Single-pass vectorized EMA bundle on 1H closes (`9, 16, 20, 50, 64`).
#[derive(Clone, Copy, Default)]
struct Ema1hSet {
    valid: bool,
    e9: f64,
    e16: f64,
    e20: f64,
    e50: f64,
    e64: f64,
}

#[inline]
fn compute_ema1h_set(close: &[f64]) -> Ema1hSet {
    let n = close.len();
    if n < 2 {
        return Ema1hSet::default();
    }
    let slice = &close[n.saturating_sub(320)..];
    let mut seed = 0.0;
    for &x in slice {
        if x.is_finite() {
            seed = x;
            break;
        }
    }
    if seed == 0.0 && !slice.iter().any(|x| x.is_finite()) {
        return Ema1hSet::default();
    }
    const ALPHAS: [f64; 5] = [
        2.0 / 10.0,
        2.0 / 17.0,
        2.0 / 21.0,
        2.0 / 51.0,
        2.0 / 65.0,
    ];
    let mut state = [seed; 5];
    for &x in slice {
        if x.is_finite() {
            for k in 0..5 {
                state[k] += ALPHAS[k] * (x - state[k]);
            }
        }
    }
    Ema1hSet {
        valid: true,
        e9: state[0],
        e16: state[1],
        e20: state[2],
        e50: state[3],
        e64: state[4],
    }
}

#[derive(Clone, Copy, Default)]
struct PreAsset {
    has_data: bool,
    b15_fresh: bool,
    cur_px: f64,
    atr_1h: f64,
    eff_atr_1h: f64,
    atr_4h: f64,
    atr_comp_1h: f64,
    atr_comp_4h: f64,
    er_4h: f64,
    er_1h: f64,
    rsi_1h: f64,
    rsi_1h_prev: f64,
    rsi_4h: f64,
    close_loc: f64,
    tr_ratio_1h: f64,
    daily_vol_px: f64,
    daily_vol_pct: f64,
    chg_1h_pct: f64,
    chg_4h_pct: f64,
    chg_24h_pct: f64,
    l2_imbalance: f64,
    funding_rate: f64,
    oi_delta_4h_pct: f64,
    vol_ratio_1h: f64,
    vol_ratio_max: f64,
    vol_ratio_3b_1h: f64,
    ema1h: Ema1hSet,
    ema4h: Ema4hSet,
    rs_score: f64,
    rs_rank_24: usize,
    cs_norm_move: f64,
    has_rv_series: bool,
    rv_steps: [f64; RV_STEPS],
}

/// `[0] INTRADAY_MOMENTUM` (`BREAKOUT` Primary Pillar — `1H + 4H` Donchian / Structural Breakout,
/// optionally micro-enriched by fresh `15m` and live `L2` depth):
/// - Fires at full strength on `1H + 4H` even when `15m` is empty!
/// - Zero arbitrary "already rose" (`chg_24h`) ban; only guards against climax blow-off rejection wicks
///   and low-ER / low-volume chop fakeouts.
fn eval_intraday_momentum(
    b15: &BarView<'_>,
    b1h: &BarView<'_>,
    b4h: &BarView<'_>,
    m: &PreAsset,
) -> (f64, bool) {
    let n4 = b4h.len();
    let n1 = b1h.len();
    let n15 = if m.b15_fresh { b15.len() } else { 0 };
    if n1 < 4 && n4 < 4 && n15 < 5 {
        return (0.0, false);
    }

    let cur_px = m.cur_px;
    let eff_atr = m.eff_atr_1h;
    let atr_4h = m.atr_4h.max(eff_atr);

    let ema20_1h = if m.ema1h.valid {
        m.ema1h.e20
    } else if m.ema4h.valid {
        m.ema4h.e8
    } else {
        cur_px
    };
    let (ema20_4h, ema50_4h) = if m.ema4h.valid {
        (m.ema4h.e20, m.ema4h.e50)
    } else if m.ema1h.valid {
        (m.ema1h.e50, m.ema1h.e64)
    } else {
        (cur_px, cur_px)
    };

    // Diurnal-clean Donchian channels: 24x1H (1 full 24h cycle) and 12x4H (2 full 24h cycles, matching wfo.rs)
    let (hi_1h, lo_1h) = if n1 >= 4 {
        let p_end = n1 - 1;
        let w = 24.min(p_end);
        (
            highest_high(&b1h.high[..p_end], w),
            lowest_low(&b1h.low[..p_end], w),
        )
    } else {
        (0.0, 0.0)
    };

    let (hi_4h, lo_4h) = if n4 >= 4 {
        let p_end = n4 - 1;
        let w = 12.min(p_end);
        (
            highest_high(&b4h.high[..p_end], w),
            lowest_low(&b4h.low[..p_end], w),
        )
    } else {
        (0.0, 0.0)
    };

    let (hi16_15m, lo16_15m) = if n15 >= 5 {
        let p_end = n15 - 1;
        let w16 = 16.min(p_end);
        (
            highest_high(&b15.high[..p_end], w16),
            lowest_low(&b15.low[..p_end], w16),
        )
    } else {
        (0.0, 0.0)
    };

    // Require fresh bar-close breakout trigger (not multi-hour stale drift)
    let prev_1h_c = if n1 >= 2 { b1h.close[n1 - 2] } else { cur_px };
    let fresh_1h_up = n1 < 20 || prev_1h_c <= hi_1h * 1.002;
    let fresh_1h_dn = n1 < 20 || prev_1h_c >= lo_1h * 0.998;

    // Reject dead-chop range pokes unless backed by decisive squeeze-ignition volume.
    let vol_15m = if n15 >= 5 { volume_ratio(b15.vol, 20) } else { 0.0 };
    let vol_r = if n1 >= 4 {
        m.vol_ratio_1h.max(vol_15m).max(0.88 * m.vol_ratio_max)
    } else {
        m.vol_ratio_max
    };
    let tr_r = m.tr_ratio_1h;
    if m.er_4h < 0.22 {
        return (0.0, false);
    }
    // Reject extreme >5.2% single-hour news/reopen gap spikes when volatility was already expanded
    if n4 >= 85 && m.chg_1h_pct.abs() > 5.2 && m.atr_comp_4h > 1.15 {
        return (0.0, false);
    }

    let brk_4h_up =
        hi_4h > 0.0 && cur_px > hi_4h && (hi_1h <= 0.0 || cur_px >= hi_1h * 0.999) && fresh_1h_up;
    let brk_1h_up =
        hi_1h > 0.0 && cur_px > hi_1h && cur_px > ema20_1h && ema20_4h >= ema50_4h * 0.998 && fresh_1h_up;
    let brk_15m_up = hi16_15m > 0.0
        && cur_px > hi16_15m
        && hi_1h > 0.0
        && cur_px >= hi_1h * 0.998
        && ema20_4h > ema50_4h;

    let brk_4h_dn =
        lo_4h > 0.0 && cur_px < lo_4h && (lo_1h <= 0.0 || cur_px <= lo_1h * 1.001) && fresh_1h_dn;
    let brk_1h_dn =
        lo_1h > 0.0 && cur_px < lo_1h && cur_px < ema20_1h && ema20_4h <= ema50_4h * 1.002 && fresh_1h_dn;
    let brk_15m_dn = lo16_15m > 0.0
        && cur_px < lo16_15m
        && lo_1h > 0.0
        && cur_px <= lo_1h * 1.002
        && ema20_4h < ema50_4h;

    let mut is_wide_4h_break = false;

    let mut raw = if brk_4h_up || brk_1h_up || brk_15m_up {
        let (base, excess) = if brk_4h_up {
            is_wide_4h_break = true;
            (12.6, ((cur_px - hi_4h) / atr_4h).clamp(0.0, 1.5))
        } else if brk_1h_up {
            (11.2, ((cur_px - hi_1h) / eff_atr).clamp(0.0, 1.5))
        } else {
            (8.6, ((cur_px - hi16_15m) / eff_atr).clamp(0.0, 1.2))
        };
        base + 2.4 * excess + if brk_15m_up && brk_4h_up { 0.8 } else { 0.0 }
    } else if brk_4h_dn || brk_1h_dn || brk_15m_dn {
        let (base, excess) = if brk_4h_dn {
            is_wide_4h_break = true;
            (12.6, ((lo_4h - cur_px) / atr_4h).clamp(0.0, 1.5))
        } else if brk_1h_dn {
            (11.2, ((lo_1h - cur_px) / eff_atr).clamp(0.0, 1.5))
        } else {
            (8.6, ((lo16_15m - cur_px) / eff_atr).clamp(0.0, 1.2))
        };
        -(base + 2.4 * excess + if brk_15m_dn && brk_4h_dn { 0.8 } else { 0.0 })
    } else {
        0.0
    };

    if raw.abs() < 1e-9 {
        return (0.0, false);
    }

    let dir = raw.signum();

    // Participation confirmation: require genuine volume (>= 1.25x) so low-volume fakeouts never fire!
    if vol_r < 1.22 && !(n4 < 30 && tr_r >= 1.35) {
        return (0.0, false);
    }
    let oi_aligned = dir * m.oi_delta_4h_pct;
    let expansion_strength = (vol_r - 1.24).max(tr_r - 1.30);
    if expansion_strength >= 0.02 {
        raw += dir * (2.6 * expansion_strength.min(1.5));
        if oi_aligned >= 0.40 {
            raw += dir * 0.8;
        }
    } else {
        raw *= 0.82;
    }

    // Candle close location [0..1] anti-fakeout guard.
    if dir > 0.0 {
        if m.close_loc < 0.62 {
            raw *= 0.36;
        } else if m.close_loc >= 0.75 {
            raw += 0.9;
        }
        if !brk_4h_up && (ema20_4h < ema50_4h || cur_px < ema50_4h * 0.995) {
            raw *= 0.45;
        }
    } else {
        if m.close_loc > 0.38 {
            raw *= 0.36;
        } else if m.close_loc <= 0.25 {
            raw -= 0.9;
        }
        if !brk_4h_dn && (ema20_4h > ema50_4h || cur_px > ema50_4h * 1.005) {
            raw *= 0.45;
        }
    }

    // Cross-sectional rs_rank_24 leader/laggard confirmation (symmetric Long & Short; damp median ranks 10..15).
    if dir > 0.0 {
        if m.rs_rank_24 <= 6 {
            raw = raw * 1.20 + if m.rs_rank_24 <= 3 { 1.2 } else { 0.5 };
        } else if m.rs_rank_24 <= 9 {
            raw *= 1.04;
        } else if m.rs_rank_24 >= 16 {
            raw *= 0.52;
        } else {
            raw *= 0.68;
        }
    } else if m.rs_rank_24 >= 19 {
        raw = raw * 1.20 - if m.rs_rank_24 >= 22 { 1.2 } else { 0.5 };
    } else if m.rs_rank_24 >= 16 {
        raw *= 1.04;
    } else if m.rs_rank_24 <= 9 {
        raw *= 0.52;
    } else {
        raw *= 0.68;
    }

    let aligned_l2 = dir * m.l2_imbalance;
    if aligned_l2.abs() > 0.02 {
        raw *= (1.0 + 0.18 * aligned_l2).clamp(0.65, 1.22);
    }

    // Symmetric anti-exhaustion guard: check `rsi_1h_prev` so a genuine squeeze/range breakout bar
    // (jumping from RSI ~50 -> 75) fires at full strength while late chases when ALREADY stretched
    // (`rsi_1h_prev > 64.0` or `< 36.0`) are blocked symmetrically!
    if (dir > 0.0 && m.rsi_1h_prev > 64.0 && m.rsi_1h > 68.0)
        || (dir < 0.0 && m.rsi_1h_prev < 36.0 && m.rsi_1h < 32.0)
        || (dir > 0.0 && m.rsi_1h > 88.0)
        || (dir < 0.0 && m.rsi_1h < 12.0)
    {
        return (0.0, false);
    }

    (clamp_score(raw), is_wide_4h_break)
}

/// `[1] PULLBACK_RECLAIM` (`CONTINUATION` Tactical Pillar — `4H` Trend + `1H` Value-Zone Reclaim
/// OR High-Tight `1H EMA9` Flag Continuation):
fn eval_pullback_reclaim(
    b15: &BarView<'_>,
    b1h: &BarView<'_>,
    b4h: &BarView<'_>,
    m: &PreAsset,
) -> f64 {
    let n4 = b4h.len();
    let n1 = b1h.len();
    let n15 = if m.b15_fresh { b15.len() } else { 0 };
    if (n4 < 6 && n1 < 24) || (n1 < 3 && n15 < 4) {
        return 0.0;
    }

    let cur_px = m.cur_px;
    let eff_atr_1h = m.eff_atr_1h;
    let atr_4h = m.atr_4h.max(1e-8);

    let (ema20_4h, ema50_4h, ewmac_4h) = if m.ema4h.valid {
        (m.ema4h.e20, m.ema4h.e50, m.ema4h.e16 - m.ema4h.e64)
    } else {
        let e20 = ema_last(b1h.close, 80);
        let e50 = ema_last(b1h.close, 200);
        (e20, e50, e20 - e50)
    };

    let (ema9_1h, ema20_1h, ema50_1h) = if m.ema1h.valid {
        (m.ema1h.e9, m.ema1h.e20, m.ema1h.e50)
    } else {
        (
            ema_last(b15.close, 36),
            ema_last(b15.close, 80),
            ema_last(b15.close, 200),
        )
    };

    // Trend continuation requires directional 4H efficiency (`er_4h >= 0.22`) AND genuine volume expansion
    // (`vol_ratio_max >= 1.22`, allowing steady >= 0.98x volume only on runaway >=10% high-ER trend leaders).
    let vol_ok = n1 < 24
        || m.vol_ratio_max >= 1.22
        || (m.vol_ratio_max >= 0.98 && m.er_4h >= 0.65 && m.chg_24h_pct.abs() >= 10.0);
    if m.er_4h < 0.22 || !vol_ok {
        return 0.0;
    }

    let trend_up = ((ema20_4h > ema50_4h && ewmac_4h >= -0.05 * atr_4h)
        || (ewmac_4h > 0.25 * atr_4h && cur_px > ema20_4h))
        && cur_px >= ema50_4h * 0.990;
    let trend_dn = ((ema20_4h < ema50_4h && ewmac_4h <= 0.05 * atr_4h)
        || (ewmac_4h < -0.25 * atr_4h && cur_px < ema20_4h))
        && cur_px <= ema50_4h * 1.010;
    if !trend_up && !trend_dn {
        return 0.0;
    }

    let bull_candle = (n1 >= 1 && cur_px > b1h.open[n1 - 1])
        || (n1 >= 2 && cur_px > b1h.close[n1 - 2])
        || (n15 >= 1 && cur_px > b15.open[n15 - 1]);
    let bear_candle = (n1 >= 1 && cur_px < b1h.open[n1 - 1])
        || (n1 >= 2 && cur_px < b1h.close[n1 - 2])
        || (n15 >= 1 && cur_px < b15.open[n15 - 1]);

    let trigger_ma_up = if n15 >= 4 {
        ema_last(b15.close, 9).min(ema9_1h)
    } else {
        ema9_1h * 0.9985
    };
    let trigger_ma_dn = if n15 >= 4 {
        ema_last(b15.close, 9).max(ema9_1h)
    } else {
        ema9_1h * 1.0015
    };

    if trend_up && bull_candle && m.close_loc >= 0.56 && (n1 < 25 || m.chg_24h_pct > 0.15) {
        if m.rsi_1h > 93.0
            || (m.rsi_1h > 88.0 && m.close_loc < 0.55)
            || (n1 >= 30 && m.chg_1h_pct > (1.25 * m.daily_vol_pct).max(2.90))
        {
            return 0.0;
        }
        let recent_low = if n1 >= 2 {
            let l1 = lowest_low(&b1h.low[..n1], 5.min(n1));
            if n15 >= 2 {
                l1.min(lowest_low(b15.low, 8.min(n15)))
            } else {
                l1
            }
        } else {
            lowest_low(b15.low, 8.min(n15))
        };
        let prev_1h_hi = if n1 >= 2 { b1h.high[n1 - 2] } else { cur_px };
        let prev_1h_c = if n1 >= 2 { b1h.close[n1 - 2] } else { cur_px };
        let had_pullback_bar = n1 < 3
            || b1h.close[n1 - 2] <= b1h.open[n1 - 2] * 1.0005
            || b1h.close[n1 - 3] <= b1h.open[n1 - 3] * 1.0005
            || b1h.low[n1 - 1] <= ema9_1h * 1.001;

        let trend_str = ((ema20_4h - ema50_4h).max(ewmac_4h * 0.75) / atr_4h).clamp(0.08, 1.8);
        let dip_dist_ema20 = (recent_low - ema20_1h) / eff_atr_1h;
        let cur_dist_ema20 = ((cur_px - ema20_1h) / eff_atr_1h).abs();

        let touched_ema20_zone = dip_dist_ema20 <= 0.80 && dip_dist_ema20 >= -1.40;
        if m.rs_rank_24 <= 8
            && touched_ema20_zone
            && had_pullback_bar
            && cur_px >= trigger_ma_up
            && (n1 < 2 || cur_px > prev_1h_c)
            && cur_dist_ema20 <= 1.75
            && (34.0..=73.0).contains(&m.rsi_1h)
        {
            let prox = (1.0 - 0.30 * (cur_dist_ema20 / 1.5).clamp(0.0, 1.0)).clamp(0.45, 1.0);
            let mut score = 10.8 + 3.4 * prox + 2.4 * trend_str;
            if ema20_1h >= ema50_1h {
                score += 1.2;
            }
            if m.rs_rank_24 <= 6 {
                score += 1.4;
            }
            return clamp_score(score);
        }

        let dip_dist_ema9 = (recent_low - ema9_1h) / eff_atr_1h;
        let cur_dist_ema9 = (cur_px - ema9_1h) / eff_atr_1h;
        let eff_er = m.er_4h.max(0.85 * m.er_1h);
        let body_ok_up = m.rsi_1h <= 74.0
            || n1 < 1 || (cur_px - b1h.open[n1 - 1]) >= 0.45 * eff_atr_1h;
        if eff_er >= 0.40
            && m.rs_rank_24 <= 8
            && ema9_1h > ema20_1h
            && ema20_1h >= ema50_1h
            && had_pullback_bar
            && body_ok_up
            && dip_dist_ema9 <= 0.90
            && (0.0..=2.30).contains(&cur_dist_ema9)
            && m.close_loc >= 0.60
            && (n1 < 24 || m.vol_ratio_max >= 0.95)
            && (n1 < 2 || cur_px > prev_1h_hi)
        {
            let mut score = 11.4 + 2.6 * trend_str + 2.4 * eff_er;
            if m.rs_rank_24 <= 4 {
                score += 1.5;
            }
            return clamp_score(score);
        }
    }

    if trend_dn && bear_candle && m.close_loc <= 0.44 && (n1 < 25 || m.chg_24h_pct < -0.15) {
        if m.rsi_1h < 7.0
            || (m.rsi_1h < 12.0 && m.close_loc > 0.45)
            || (n1 >= 30 && m.chg_1h_pct < -(1.25 * m.daily_vol_pct).max(2.90))
        {
            return 0.0;
        }
        let recent_high = if n1 >= 2 {
            let h1 = highest_high(&b1h.high[..n1], 5.min(n1));
            if n15 >= 2 {
                h1.max(highest_high(b15.high, 8.min(n15)))
            } else {
                h1
            }
        } else {
            highest_high(b15.high, 8.min(n15))
        };
        let prev_1h_lo = if n1 >= 2 { b1h.low[n1 - 2] } else { cur_px };
        let prev_1h_c = if n1 >= 2 { b1h.close[n1 - 2] } else { cur_px };
        let had_bounce_bar = n1 < 3
            || b1h.close[n1 - 2] >= b1h.open[n1 - 2] * 0.9995
            || b1h.close[n1 - 3] >= b1h.open[n1 - 3] * 0.9995
            || b1h.high[n1 - 1] >= ema9_1h * 0.999;

        let trend_str = ((ema50_4h - ema20_4h).max(-ewmac_4h * 0.75) / atr_4h).clamp(0.08, 1.8);
        let rally_dist_ema20 = (recent_high - ema20_1h) / eff_atr_1h;
        let cur_dist_ema20 = ((cur_px - ema20_1h) / eff_atr_1h).abs();

        let touched_ema20_zone = rally_dist_ema20 >= -0.80 && rally_dist_ema20 <= 1.40;
        if m.rs_rank_24 >= 17
            && touched_ema20_zone
            && had_bounce_bar
            && cur_px <= trigger_ma_dn
            && (n1 < 2 || cur_px < prev_1h_c)
            && cur_dist_ema20 <= 1.75
            && (27.0..=66.0).contains(&m.rsi_1h)
        {
            let prox = (1.0 - 0.30 * (cur_dist_ema20 / 1.5).clamp(0.0, 1.0)).clamp(0.45, 1.0);
            let mut score = -(10.8 + 3.4 * prox + 2.4 * trend_str);
            if ema20_1h <= ema50_1h {
                score -= 1.2;
            }
            if m.rs_rank_24 >= 19 {
                score -= 1.4;
            }
            return clamp_score(score);
        }

        let rally_dist_ema9 = (recent_high - ema9_1h) / eff_atr_1h;
        let cur_dist_ema9 = (ema9_1h - cur_px) / eff_atr_1h;
        let eff_er = m.er_4h.max(0.85 * m.er_1h);
        let body_ok_dn = m.rsi_1h >= 26.0
            || n1 < 1 || (b1h.open[n1 - 1] - cur_px) >= 0.45 * eff_atr_1h;
        if eff_er >= 0.40
            && m.rs_rank_24 >= 17
            && ema9_1h < ema20_1h
            && ema20_1h <= ema50_1h
            && had_bounce_bar
            && body_ok_dn
            && rally_dist_ema9 >= -0.90
            && (0.0..=2.30).contains(&cur_dist_ema9)
            && m.close_loc <= 0.40
            && (n1 < 24 || m.vol_ratio_max >= 0.95)
            && (n1 < 2 || cur_px < prev_1h_lo)
        {
            let mut score = -(11.4 + 2.6 * trend_str + 2.4 * eff_er);
            if m.rs_rank_24 >= 21 {
                score -= 1.5;
            }
            return clamp_score(score);
        }
    }

    0.0
}

/// `[2] SQUEEZE_IGNITION` (`BREAKOUT` Volatility-Compression & Crowd-Positioning Squeeze Pillar):
/// - Bidirectional Extreme-Fear Smart-Money / Funding Squeeze for Crypto & Crypto-Beta (`P06`).
/// - Universal `1H + 4H` Bollinger-inside-Keltner AND ATR-Contraction (`NR` base) release across all 24 swaps.
fn eval_squeeze_ignition(
    idx: usize,
    b15: &BarView<'_>,
    b1h: &BarView<'_>,
    b4h: &BarView<'_>,
    m: &PreAsset,
    intel: &IntelSnapshot,
    intel_valid: bool,
    genome: &Genome,
) -> f64 {
    let n1 = b1h.len();
    let n4 = b4h.len();
    let n15 = if m.b15_fresh { b15.len() } else { 0 };
    if n1 < 5 && n4 < 5 && n15 < 5 {
        return 0.0;
    }

    let cur_px = m.cur_px;
    let ema9_1h = if m.ema1h.valid {
        m.ema1h.e9
    } else if m.ema4h.valid {
        m.ema4h.e8
    } else {
        ema_last(b15.close, 36)
    };

    let (hi4_1h, lo4_1h, hi6_1h, lo6_1h) = if n1 >= 2 {
        let p = n1 - 1;
        let w4 = 4.min(p);
        let w6 = 6.min(p);
        (
            highest_high(&b1h.high[..p], w4),
            lowest_low(&b1h.low[..p], w4),
            highest_high(&b1h.high[..p], w6),
            lowest_low(&b1h.low[..p], w6),
        )
    } else {
        (0.0, 0.0, 0.0, 0.0)
    };

    let (hi4_15m, lo4_15m) = if n15 >= 2 {
        let p = n15 - 1;
        let w = 4.min(p);
        (
            highest_high(&b15.high[..p], w),
            lowest_low(&b15.low[..p], w),
        )
    } else {
        (0.0, 0.0)
    };

    let breaks_4bar_high = cur_px > ema9_1h
        && ((hi4_1h > 0.0 && cur_px > hi4_1h) || (hi4_15m > 0.0 && cur_px > hi4_15m));
    let breaks_4bar_low = cur_px < ema9_1h
        && ((lo4_1h > 0.0 && cur_px < lo4_1h) || (lo4_15m > 0.0 && cur_px < lo4_15m));

    let vol_r = if n1 >= 4 { m.vol_ratio_1h } else { m.vol_ratio_max };
    let spec = &ACTIVE_SWAPS[idx];

    let (hi12_1h, lo12_1h) = if n1 >= 4 {
        let p = n1 - 1;
        let w = 12.min(p);
        (highest_high(&b1h.high[..p], w), lowest_low(&b1h.low[..p], w))
    } else {
        (hi6_1h, lo6_1h)
    };
    let prev_c = if n1 >= 2 { b1h.close[n1 - 2] } else { cur_px };
    let breaks_6h_up =
        breaks_4bar_high && hi6_1h > 0.0 && cur_px > hi6_1h && (n1 < 12 || prev_c <= hi6_1h * 1.001);
    let breaks_6h_dn =
        breaks_4bar_low && lo6_1h > 0.0 && cur_px < lo6_1h && (n1 < 12 || prev_c >= lo6_1h * 0.999);
    let breaks_12h_up =
        breaks_4bar_high && hi12_1h > 0.0 && cur_px > hi12_1h && (n1 < 16 || prev_c <= hi12_1h * 1.001);
    let breaks_12h_dn =
        breaks_4bar_low && lo12_1h > 0.0 && cur_px < lo12_1h && (n1 < 16 || prev_c >= lo12_1h * 0.999);

    if spec.is_crypto_beta {
        let funding = m.funding_rate;
        if intel_valid {
            if let Some(flow) = asset_flow_for_swap(idx, intel) {
                let fg = intel.fear_greed;
                let sm = flow.smart_money_long_pct;
                let retail_ls = flow.retail_ls_ratio;
                let oi_chg = if flow.oi_delta_4h_pct.abs() > 1e-6 {
                    flow.oi_delta_4h_pct
                } else {
                    m.oi_delta_4h_pct
                };

                // P06 Offensive + Anti-Knife-Catch Long Squeeze:
                if fg <= genome.extreme_fear_max && sm >= genome.sm_squeeze_long_pct {
                    if !breaks_4bar_high {
                        return 0.0;
                    }
                    let sm_excess = ((sm - genome.sm_squeeze_long_pct) / 25.0).clamp(0.0, 1.0);
                    let fg_depth = ((genome.extreme_fear_max - fg) / 15.0).clamp(0.0, 1.0);
                    let mut s = 12.0 + 2.6 * sm_excess + 1.6 * fg_depth;
                    if hi4_1h > 0.0 && cur_px > hi4_1h {
                        s += 1.4;
                    }
                    if vol_r >= 1.15 || funding < 0.0 || oi_chg > 0.25 {
                        s += 1.4;
                    }
                    return s.clamp(10.0, 19.2);
                }

                // Symmetric Crowded Retail Long / High-Funding Short Squeeze:
                let retail_crowded = retail_ls >= 2.3 && sm >= 0.0 && sm <= 45.0;
                if retail_crowded || funding > 0.00028 {
                    if breaks_4bar_low {
                        let ls_excess = if retail_crowded {
                            ((retail_ls - 2.3) / 1.5).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let fund_excess = if funding > 0.00028 {
                            ((funding - 0.00028) / 0.0005).clamp(0.25, 1.0)
                        } else {
                            0.0
                        };
                        let mut s = 11.2 + 2.6 * ls_excess + 2.4 * fund_excess;
                        if lo4_1h > 0.0 && cur_px < lo4_1h {
                            s += 1.3;
                        }
                        if vol_r >= 1.15 || oi_chg < -0.25 {
                            s += 0.9;
                        }
                        return -(s.clamp(10.0, 18.5));
                    }
                }
            }
        }

        // Causal historical bar-funding / 3d washout-crowd squeeze (aligned with wfo.rs:2544-2565):
        let chg_3d = if n4 > 18 {
            pct_change(cur_px, b4h.close[n4 - 19])
        } else if n1 > 72 {
            pct_change(cur_px, b1h.close[n1 - 73])
        } else {
            m.chg_24h_pct
        };
        if (funding >= 0.00025 || (chg_3d >= 9.5 && m.rsi_4h >= 62.0))
            && breaks_6h_dn
            && m.close_loc <= 0.40
            && m.rsi_1h >= 32.0
            && (vol_r >= 1.05 || m.tr_ratio_1h >= 1.15)
        {
            let brk = ((lo6_1h - cur_px).max(0.0) / m.eff_atr_1h).clamp(0.1, 1.6);
            let fund_boost = ((funding - 0.0002) * 12_000.0).clamp(0.0, 3.0);
            let s = (11.0 + 2.8 * brk + fund_boost).clamp(10.0, 18.4);
            return -s;
        }
        if !intel_valid
            && (funding <= -0.00004 || (chg_3d <= -6.8 && m.rsi_4h <= 42.0))
            && breaks_6h_up
            && m.close_loc >= 0.60
            && m.rsi_1h <= 72.0
            && (vol_r >= 1.05 || m.tr_ratio_1h >= 1.15)
        {
            let brk = ((cur_px - hi6_1h).max(0.0) / m.eff_atr_1h).clamp(0.1, 1.6);
            let fund_boost = if funding < 0.0 {
                (-funding * 15_000.0).clamp(0.0, 3.2)
            } else {
                0.0
            };
            let s = (11.2 + 3.0 * brk + fund_boost).clamp(10.0, 18.8);
            return s;
        }
    }

    // Universal Multi-Timeframe Volatility Squeeze Release (4H BB-inside-KC / ATR Contraction, aligned with wfo.rs:2567-2578):
    if (n4 >= 20 || n1 >= 24)
        && m.er_4h >= 0.20
        && vol_r >= 1.22
        && (breaks_12h_up || breaks_12h_dn)
    {
        // Measure z-score on 4H (3.3-day) bars when available so US overnight 1H flat bars never fake a squeeze!
        let (sq_now_4h, _, z_now) = if n4 >= 20 {
            bollinger_keltner_squeeze(b4h.high, b4h.low, b4h.close, 20)
        } else {
            bollinger_keltner_squeeze(b1h.high, b1h.low, b1h.close, 20)
        };
        let release_up = z_now >= 0.95
            && breaks_12h_up
            && m.close_loc >= 0.62
            && !(m.rsi_1h_prev > 64.0 && m.rsi_1h > 68.0);
        let release_dn = z_now <= -0.95
            && breaks_12h_dn
            && m.close_loc <= 0.38
            && !(m.rsi_1h_prev < 36.0 && m.rsi_1h < 32.0);

        if release_up || release_dn {
            let mut was_compressed = sq_now_4h
                || m.atr_comp_4h <= 0.85
                || (spec.group == crate::types::AssetGroup::Crypto && m.atr_comp_1h <= 0.80);
            if !was_compressed && n4 >= 22 {
                let max_b4 = 5.min(n4 - 20);
                for back in 1..=max_b4 {
                    let end = n4 - back;
                    let (sq, _, _) = bollinger_keltner_squeeze(
                        &b4h.high[..end],
                        &b4h.low[..end],
                        &b4h.close[..end],
                        20,
                    );
                    if sq {
                        was_compressed = true;
                        break;
                    }
                }
            }
            if !was_compressed && spec.group == crate::types::AssetGroup::Crypto && n1 >= 22 {
                let max_b1 = 5.min(n1 - 20);
                for back in 1..=max_b1 {
                    let end = n1 - back;
                    let (sq, _, _) = bollinger_keltner_squeeze(
                        &b1h.high[..end],
                        &b1h.low[..end],
                        &b1h.close[..end],
                        20,
                    );
                    if sq {
                        was_compressed = true;
                        break;
                    }
                }
            }

            if was_compressed {
                let exp_bonus = (vol_r - 1.10).max(m.tr_ratio_1h - 1.20).clamp(0.0, 1.5);
                let s = 10.2 + 2.6 * (z_now.abs() - 0.90).min(2.2) + 2.0 * exp_bonus;
                let mag = s.min(18.6);
                return clamp_score(if release_up { mag } else { -mag });
            }
        }
    }

    0.0
}

/// `[3] TREND_CORE` (`CONTINUATION` Structural Pillar — `1H + 4H` Multi-Speed EWMAC + RS Leadership):
/// - 3-speed Carver EWMAC (`8/32`, `16/64`, `32/128`) on `4H` + `1H` alignment normalized by `daily_spaced_vol_px`.
/// - **Zero `chg_24h > max_early` or `ext_4h > 2.5` penalty!** Strong trend leaders keep full conviction;
///   only extreme climax blow-off reversal wicks (`RSI_1H > 88` / `< 12` with rejection wick) are damped.
fn eval_trend_core(b1h: &BarView<'_>, b4h: &BarView<'_>, m: &PreAsset) -> f64 {
    let n4 = b4h.len();
    let n1 = b1h.len();
    if n4 < 8 && n1 < 16 {
        return 0.0;
    }

    let dv = m.daily_vol_px.max(1e-8);

    let ewmac_4h = if n4 >= 8 && m.ema4h.valid {
        let f_fast = (((m.ema4h.e8 - m.ema4h.e32) / dv) * 14.8).clamp(-20.0, 20.0);
        let f_med = (((m.ema4h.e16 - m.ema4h.e64) / dv) * 10.6).clamp(-20.0, 20.0);
        let f_slow = (((m.ema4h.e32 - m.ema4h.e128) / dv) * 7.5).clamp(-20.0, 20.0);
        (((f_fast + f_med + f_slow) / 3.0) * 1.15).clamp(-20.0, 20.0)
    } else {
        let e32 = ema_last(b1h.close, 32);
        let e128 = ema_last(b1h.close, 128);
        (((e32 - e128) / dv) * 14.8).clamp(-20.0, 20.0)
    };

    let ewmac_1h = if n1 >= 8 && m.ema1h.valid {
        let fast_1h = ((m.ema1h.e9 - m.ema1h.e20) / dv) * 20.0;
        let med_1h = ((m.ema1h.e16 - m.ema1h.e64) / dv) * 14.0;
        (0.45 * fast_1h + 0.55 * med_1h).clamp(-20.0, 20.0)
    } else {
        ewmac_4h
    };

    let ema20_1h = if m.ema1h.valid { m.ema1h.e20 } else { m.cur_px };
    let ext_1h = (m.cur_px - ema20_1h) / m.eff_atr_1h;

    let mut score = if ewmac_4h * ewmac_1h >= 0.0 {
        let mut blended = 0.68 * ewmac_4h + 0.32 * ewmac_1h;
        if m.er_4h >= 0.36 {
            blended *= 1.0 + 0.24 * (m.er_4h - 0.36).min(0.45);
        }
        if (blended > 0.0 && ext_1h < -0.75) || (blended < 0.0 && ext_1h > 0.75) {
            blended *= 0.55;
        }
        blended
    } else {
        0.42 * ewmac_4h + 0.16 * ewmac_1h
    };

    if score.abs() < 1e-6 {
        return 0.0;
    }

    if score > 0.0 {
        if m.rs_rank_24 <= 6 {
            score = score * 1.16 + 1.0;
        } else if m.rs_rank_24 <= 12 {
            score *= 1.04;
        } else if m.rs_rank_24 >= 17 {
            score *= 0.58;
        }
    } else if m.rs_rank_24 >= 19 {
        score = score * 1.16 - 1.0;
    } else if m.rs_rank_24 >= 13 {
        score *= 1.04;
    } else if m.rs_rank_24 <= 8 {
        score *= 0.58;
    }

    let aligned_l2 = score.signum() * m.l2_imbalance;
    if aligned_l2.abs() > 0.02 {
        score *= (1.0 + 0.10 * aligned_l2).clamp(0.85, 1.12);
    }

    let cur_open_1h = if n1 >= 1 { b1h.open[n1 - 1] } else { m.cur_px };
    let snapping_down_from_high = score > 0.0
        && m.cur_px < cur_open_1h
        && m.close_loc <= 0.40
        && (m.rsi_1h_prev >= 66.0 || ext_1h >= 1.5);
    let snapping_up_from_low = score < 0.0
        && m.cur_px > cur_open_1h
        && m.close_loc >= 0.60
        && (m.rsi_1h_prev <= 36.0 || ext_1h <= -1.5);

    // Also damp lagging TREND_CORE during an active post-washout / post-climax V-reversal hold
    // (`low_18h` / `high_18h` stretched >= 2.1*daily_vol from 4H EMA20 and price holding >= 0.25*dv recovery)
    // so `exits.rs` never kills an intact REVERSAL trade prematurely via lagging 4H TREND_CORE!
    let ema20_4h_ref = if m.ema4h.valid { m.ema4h.e20 } else { ema20_1h };
    let holding_washout_recovery = score < 0.0
        && n1 >= 6
        && {
            let lo18 = lowest_low(b1h.low, 18.min(n1));
            (lo18 - ema20_4h_ref) <= -2.10 * dv
                && (m.cur_px - lo18) >= 0.25 * dv
                && m.rsi_1h <= 62.0
        };
    let holding_climax_rejection = score > 0.0
        && n1 >= 6
        && {
            let hi18 = highest_high(b1h.high, 18.min(n1));
            (hi18 - ema20_4h_ref) >= 2.10 * dv
                && (hi18 - m.cur_px) >= 0.25 * dv
                && m.rsi_1h >= 38.0
        };

    if snapping_down_from_high
        || snapping_up_from_low
        || holding_washout_recovery
        || holding_climax_rejection
        || (score > 0.0 && m.rsi_1h > 88.0 && m.close_loc < 0.45 && ext_1h > 3.0)
        || (score < 0.0 && m.rsi_1h < 12.0 && m.close_loc > 0.55 && ext_1h < -3.0)
    {
        score *= 0.22;
    }

    clamp_score(score)
}

/// `[4] CLUSTER_RV` (`REVERSAL` Pillar — Capitulation Washout / Blow-Off Climax Reversal + Chop RV):
/// - **Branch 1 (Capitulation / Climax Reversal, active across ALL `er_4h` regimes)**:
///   Detects `>= 2.2σ` Bollinger / ATR / vol-normalized 24h washout or blow-off stretch paired with
///   a confirmed `1H` bullish reclaim or bearish rejection candle + `RSI_1H` directional hook.
/// - **Branch 2 (Low-ER Cluster Relative-Value Mean Reversion, `er_4h < 0.38`)**:
///   Fades `[1.15, 3.2]` leave-one-out cluster residual z-score with candle turn confirmation.
fn eval_cluster_rv(
    idx: usize,
    _b15: &BarView<'_>,
    b1h: &BarView<'_>,
    b4h: &BarView<'_>,
    m: &PreAsset,
    resid_z: f64,
    intel: &IntelSnapshot,
    intel_valid: bool,
) -> (f64, f64) {
    let n1 = b1h.len();
    let n4 = b4h.len();
    let cur_px = m.cur_px;
    let eff_atr = m.eff_atr_1h;

    // Branch 1: Capitulation Washout / Climax Blow-Off Reversal (`4H` multi-day volatility + `1H` reclaim,
    // immune to US overnight 1H Bollinger compression!)
    let dv_px = m.daily_vol_px.max(eff_atr * 2.0);
    if n1 >= 6 || n4 >= 6 {
        let (low_4b, high_4b, prev_close, cur_open) = if n1 >= 4 {
            (
                lowest_low(b1h.low, 6.min(n1)),
                highest_high(b1h.high, 6.min(n1)),
                b1h.close[n1 - 2],
                b1h.open[n1 - 1],
            )
        } else {
            (
                lowest_low(b4h.low, 3.min(n4)),
                highest_high(b4h.high, 3.min(n4)),
                b4h.close[n4 - 2],
                b4h.open[n4 - 1],
            )
        };

        // Measure Bollinger mean & std over 4H bars (24 x 4H = 4 full diurnal days) whenever available!
        let (bb_mid, bb_std) = if n4 >= 12 {
            let win = 24.min(n4);
            let mid = sma_last(b4h.close, win);
            let mut sq = 0.0;
            for &v in &b4h.close[n4 - win..] {
                if v.is_finite() {
                    let d = v - mid;
                    sq += d * d;
                }
            }
            (mid, (sq / (win as f64)).max(0.0).sqrt().max(0.65 * dv_px))
        } else {
            let win = 48.min(n1);
            let mid = sma_last(b1h.close, win);
            let mut sq = 0.0;
            for &v in &b1h.close[n1 - win..] {
                if v.is_finite() {
                    let d = v - mid;
                    sq += d * d;
                }
            }
            (mid, (sq / (win as f64)).max(0.0).sqrt().max(0.65 * dv_px))
        };

        let ema20_4h = if m.ema4h.valid {
            m.ema4h.e20
        } else if m.ema1h.valid {
            m.ema1h.e64
        } else {
            bb_mid
        };

        let z_low = if bb_std > 1e-12 {
            (low_4b - bb_mid) / bb_std
        } else {
            0.0
        };
        let z_high = if bb_std > 1e-12 {
            (high_4b - bb_mid) / bb_std
        } else {
            0.0
        };
        let dv_stretch_dn = (low_4b - ema20_4h) / dv_px;
        let dv_stretch_up = (high_4b - ema20_4h) / dv_px;
        let vol_norm_24h = m.chg_24h_pct / m.daily_vol_pct.max(0.60);

        let own_sm = if intel_valid {
            asset_flow_for_swap(idx, intel)
                .map(|f| f.smart_money_long_pct)
                .unwrap_or(-1.0)
        } else {
            -1.0
        };

        // 1A. Oversold Washout / Capitulation Long Reversal ("大跌后超跌反转")
        // Require genuine >=2.25sigma stretch + >=2.05x daily_vol 24h flush + climax volume (>= 1.35x)
        // + extreme RSI washout + structural 1H high reclaim (`cur_px > prev_high`)!
        let prev_high = if n1 >= 2 { b1h.high[n1 - 2] } else { prev_close };
        let prev_low = if n1 >= 2 { b1h.low[n1 - 2] } else { prev_close };
        let climax_vol = m.vol_ratio_3b_1h.max(m.vol_ratio_max) >= 1.35;
        let min_flush_pct = (2.05 * m.daily_vol_pct).max(2.6);
        let deep_washout = climax_vol
            && m.rs_rank_24 >= 18
            && (z_low <= -2.25
                || dv_stretch_dn <= -2.25
                || (vol_norm_24h <= -2.45 && z_low <= -1.90))
            && m.rsi_1h <= 31.5
            && (m.rsi_1h_prev <= 27.0 || m.rsi_1h <= 28.0)
            && m.chg_24h_pct <= -min_flush_pct;
        let reclaim_dist_up = cur_px - low_4b;
        let bull_reclaim = cur_px > cur_open
            && cur_px > prev_high
            && m.close_loc >= 0.65
            && (0.28 * dv_px..=1.35 * dv_px).contains(&reclaim_dist_up)
            && m.rsi_1h >= m.rsi_1h_prev + 2.0;

        if deep_washout && bull_reclaim {
            let stretch_mag = (-z_low - 2.15)
                .max(-dv_stretch_dn - 2.15)
                .max(-vol_norm_24h - 2.30)
                .clamp(0.10, 2.20);
            let mut s = 13.4 + 2.3 * stretch_mag;
            if m.vol_ratio_3b_1h >= 1.35 || m.vol_ratio_max >= 1.35 {
                s += 1.6 * (m.vol_ratio_3b_1h.max(m.vol_ratio_max) - 1.25).min(1.2);
            }
            if m.funding_rate < -0.00003 || own_sm >= 62.0 {
                s += 1.4;
            }
            if resid_z.is_finite() && resid_z <= -1.40 {
                s += 1.0;
            }
            let flush_sl_dist = (reclaim_dist_up.max(0.55 * dv_px) + 0.35 * dv_px)
                .clamp(1.10 * dv_px, 2.20 * dv_px);
            return (clamp_score(s.min(18.8)), flush_sl_dist);
        }

        // 1B. Overbought Climax Blow-Off Short Reversal ("暴涨衰竭超涨反转" — 100% Symmetric)
        let climax_stretch = climax_vol
            && m.rs_rank_24 <= 7
            && (z_high >= 2.25
                || dv_stretch_up >= 2.25
                || (vol_norm_24h >= 2.45 && z_high >= 1.90))
            && m.rsi_1h >= 68.5
            && (m.rsi_1h_prev >= 73.0 || m.rsi_1h >= 72.0)
            && m.chg_24h_pct >= min_flush_pct;
        let reject_dist_dn = high_4b - cur_px;
        let bear_reject = cur_px < cur_open
            && cur_px < prev_low
            && m.close_loc <= 0.35
            && (0.28 * dv_px..=1.35 * dv_px).contains(&reject_dist_dn)
            && m.rsi_1h <= m.rsi_1h_prev - 2.0;

        if climax_stretch && bear_reject {
            let stretch_mag = (z_high - 2.15)
                .max(dv_stretch_up - 2.15)
                .max(vol_norm_24h - 2.30)
                .clamp(0.10, 2.20);
            let mut s = 13.4 + 2.3 * stretch_mag;
            if m.vol_ratio_3b_1h >= 1.35 || m.vol_ratio_max >= 1.35 {
                s += 1.6 * (m.vol_ratio_3b_1h.max(m.vol_ratio_max) - 1.25).min(1.2);
            }
            if m.funding_rate > 0.00025 || (own_sm >= 0.0 && own_sm <= 38.0) {
                s += 1.4;
            }
            if resid_z.is_finite() && resid_z >= 1.40 {
                s += 1.0;
            }
            let climax_sl_dist = (reject_dist_dn.max(0.55 * dv_px) + 0.35 * dv_px)
                .clamp(1.10 * dv_px, 2.20 * dv_px);
            return (clamp_score(-(s.min(18.8))), climax_sl_dist);
        }

        // Post-reclaim thesis persistence (sub-entry score `+-4.8` while recovery holds above washout low /
        // below climax high so `exits.rs` sees intact reversal thesis without opening stale late entries!):
        if n1 >= 6 {
            let lo18 = lowest_low(b1h.low, 18.min(n1));
            let hi18 = highest_high(b1h.high, 18.min(n1));
            let z_lo18 = if bb_std > 1e-12 { (lo18 - bb_mid) / bb_std } else { 0.0 };
            let z_hi18 = if bb_std > 1e-12 { (hi18 - bb_mid) / bb_std } else { 0.0 };
            if (z_lo18 <= -2.15 || (lo18 - ema20_4h) / dv_px <= -2.15)
                && (cur_px - lo18) >= 0.25 * dv_px
                && m.rsi_1h <= 62.0
            {
                let hold_sl = ((cur_px - lo18).max(0.50 * dv_px) + 0.32 * dv_px)
                    .clamp(1.05 * dv_px, 2.20 * dv_px);
                return (4.8, hold_sl);
            }
            if (z_hi18 >= 2.20 || (hi18 - ema20_4h) / dv_px >= 2.20)
                && (hi18 - cur_px) >= 0.25 * dv_px
                && m.rsi_1h >= 38.0
            {
                let hold_sl = ((hi18 - cur_px).max(0.50 * dv_px) + 0.32 * dv_px)
                    .clamp(1.05 * dv_px, 2.20 * dv_px);
                return (-4.8, hold_sl);
            }
        }
    }

    // Branch 2: Extreme Low-ER Cluster Relative-Value Exhaustion (`er_4h < 0.22`, `|resid_z| >= 2.25`)
    if m.er_4h >= 0.22 || !resid_z.is_finite() {
        return (0.0, 0.0);
    }
    let abs_z = resid_z.abs();
    if !(2.25..=3.2).contains(&abs_z) || m.vol_ratio_max > 2.4 {
        return (0.0, 0.0);
    }

    let dir = -resid_z.signum();
    let chop_mult = ((0.22 - m.er_4h) / 0.14).clamp(0.75, 1.10);
    let mag = (11.2 + 3.8 * (abs_z - 2.25)) * chop_mult;

    let confirmed_turn = if dir > 0.0 {
        n1 >= 2
            && cur_px > b1h.open[n1 - 1]
            && cur_px > b1h.close[n1 - 2]
            && m.close_loc >= 0.62
            && m.rsi_1h <= 36.0
    } else {
        n1 >= 2
            && cur_px < b1h.open[n1 - 1]
            && cur_px < b1h.close[n1 - 2]
            && m.close_loc <= 0.38
            && m.rsi_1h >= 64.0
    };

    if !confirmed_turn {
        return (0.0, 0.0);
    }

    (clamp_score(dir * mag.min(16.8)), 1.30 * dv_px)
}

/// Computes market-structure stop distance (`suggested_sl_dist_px`) calibrated to the dominant
/// setup archetype and asset volatility so leverage naturally spans `5x` (`~1.5–3.8%` tight
/// intraday/squeeze/reversal stops) and `< 5x` (`~4.2–8.8%` high-vol `4H` swing structures).
#[inline]
fn compute_structural_sl_dist_px(
    m: &PreAsset,
    scores: &[f64; NUM_ALPHAS],
    is_wide_4h_break: bool,
    rev_flush_sl_dist: f64,
    sl_mult_1h: f64,
) -> f64 {
    let px = m.cur_px.max(1e-8);
    let sl_scale = (sl_mult_1h / 2.2).clamp(0.65, 1.65);

    let brk_mag = scores[0].abs().max(scores[2].abs());
    let cont_mag = scores[3].abs().max(scores[1].abs());
    let rev_mag = scores[4].abs();
    let confirmed_counter_rev =
        rev_mag >= 11.0 && scores[0] * scores[4] >= -2.0 && scores[3] * scores[4] <= 0.0;

    let raw_dist = if confirmed_counter_rev || (rev_mag >= brk_mag && rev_mag >= cont_mag && rev_mag >= 6.0) {
        // Reversal: invalidation beyond the capitulation/climax extreme (~2.05%..4.65% scaled by asset daily_vol_px).
        let base = if rev_flush_sl_dist > 0.0 {
            rev_flush_sl_dist
        } else {
            1.25 * m.daily_vol_px
        };
        (base * sl_scale).clamp(0.0205 * px, 0.0465 * px)
    } else if brk_mag >= cont_mag && brk_mag >= 6.0 {
        let _ = is_wide_4h_break;
        // Vol-adaptive tight structural breakout invalidation (~1.75%..3.65% -> naturally 5x leverage across
        // both low-vol US equities [1.75..2.2%] and higher-vol Crypto/Semis [2.5..3.65%] without 1.65% wick noise!).
        ((2.05 * m.atr_1h * sl_scale)
            .max(0.95 * m.atr_4h)
            .max(0.88 * m.daily_vol_px))
        .clamp(0.0175 * px, 0.0365 * px)
    } else {
        // Multi-timeframe 4H + 1H Trend Continuation: asset-vol-adaptive swing breathing room (~2.25%..4.88%)
        // proportional to each swap's own `atr_4h / daily_vol_px` (spanning 5x on moderate-vol assets and
        // 3x..4x on high-vol swaps without forcing wide 16h-stalling stops onto low-vol assets!).
        let swing_base = (1.65 * m.atr_4h).max(2.40 * m.atr_1h).max(1.18 * m.daily_vol_px);
        (swing_base * sl_scale).clamp(0.0225 * px, 0.0488 * px)
    };

    raw_dist.max(m.eff_atr_1h)
}

#[inline]
fn dominant_archetype_tag(scores: &[f64; NUM_ALPHAS], er_4h: f64) -> &'static str {
    let brk = scores[0].abs().max(scores[2].abs());
    let cont = scores[3].abs().max(scores[1].abs());
    let rev = scores[4].abs();
    let confirmed_counter_rev =
        rev >= 11.0 && scores[0] * scores[4] >= -2.0 && scores[3] * scores[4] <= 0.0;
    if brk < 1.0 && cont < 1.0 && rev < 1.0 {
        if er_4h >= 0.40 {
            "CONTINUATION"
        } else {
            "BREAKOUT"
        }
    } else if confirmed_counter_rev || (rev >= brk && rev >= cont) {
        "REVERSAL"
    } else if brk >= cont {
        "BREAKOUT"
    } else {
        "CONTINUATION"
    }
}

#[inline]
fn push_u64(buf: &mut String, mut n: u64) {
    if n == 0 {
        buf.push('0');
        return;
    }
    let mut digits = [0u8; 20];
    let mut len = 0usize;
    while n > 0 {
        digits[len] = b'0' + ((n % 10) as u8);
        n /= 10;
        len += 1;
    }
    for i in (0..len).rev() {
        buf.push(digits[i] as char);
    }
}

#[inline]
fn push_fixed_2(buf: &mut String, val: f64, force_sign: bool) {
    if !val.is_finite() {
        buf.push_str("0.00");
        return;
    }
    let clamped = val.clamp(-999_999.99, 999_999.99);
    let scaled = (clamped * 100.0).round() as i64;
    if scaled < 0 {
        buf.push('-');
    } else if force_sign {
        buf.push('+');
    }
    let abs_v = scaled.unsigned_abs();
    push_u64(buf, abs_v / 100);
    buf.push('.');
    let frac = abs_v % 100;
    buf.push((b'0' + ((frac / 10) as u8)) as char);
    buf.push((b'0' + ((frac % 10) as u8)) as char);
}

#[inline]
fn push_fixed_1_signed(buf: &mut String, val: f64) {
    if !val.is_finite() {
        buf.push_str("+0.0");
        return;
    }
    let clamped = val.clamp(-999.9, 999.9);
    let scaled = (clamped * 10.0).round() as i64;
    if scaled < 0 {
        buf.push('-');
    } else {
        buf.push('+');
    }
    let abs_v = scaled.unsigned_abs();
    push_u64(buf, abs_v / 10);
    buf.push('.');
    buf.push((b'0' + ((abs_v % 10) as u8)) as char);
}

fn build_plain_rationale(m: &PreAsset, scores: &[f64; NUM_ALPHAS], sl_dist_px: f64) -> String {
    if !m.has_data {
        return String::from("INSUFFICIENT_BARS");
    }
    let mut best_i = 0usize;
    let mut second_i = 1usize;
    if scores[1].abs() > scores[0].abs() {
        best_i = 1;
        second_i = 0;
    }
    for i in 2..NUM_ALPHAS {
        let a = scores[i].abs();
        if a > scores[best_i].abs() {
            second_i = best_i;
            best_i = i;
        } else if a > scores[second_i].abs() {
            second_i = i;
        }
    }

    let sl_pct = if m.cur_px > 0.0 {
        (sl_dist_px / m.cur_px) * 100.0
    } else {
        0.0
    };
    let arch = dominant_archetype_tag(scores, m.er_4h);

    let mut out = String::with_capacity(144);
    out.push('[');
    out.push_str(arch);
    out.push_str("] RS#");
    push_u64(&mut out, m.rs_rank_24 as u64);
    out.push_str("/24 1h=");
    push_fixed_2(&mut out, m.chg_1h_pct, true);
    out.push_str("% 4h=");
    push_fixed_2(&mut out, m.chg_4h_pct, true);
    out.push_str("% 24h=");
    push_fixed_2(&mut out, m.chg_24h_pct, true);
    out.push_str("% ER4h=");
    push_fixed_2(&mut out, m.er_4h, false);
    out.push_str(" RSI1h=");
    push_fixed_2(&mut out, m.rsi_1h, false);
    out.push_str(" VolR=");
    push_fixed_2(&mut out, m.vol_ratio_max, false);
    out.push_str(" SL=");
    push_fixed_2(&mut out, sl_pct, false);
    out.push_str("% L2=");
    push_fixed_2(&mut out, m.l2_imbalance, true);

    if scores[best_i].abs() >= 0.5 {
        out.push_str(" | ");
        out.push_str(ALPHA_NAMES[best_i]);
        out.push('(');
        push_fixed_1_signed(&mut out, scores[best_i]);
        out.push(')');
        if scores[second_i].abs() >= 2.0 {
            out.push(',');
            out.push_str(ALPHA_NAMES[second_i]);
            out.push('(');
            push_fixed_1_signed(&mut out, scores[second_i]);
            out.push(')');
        }
    }
    out
}

pub fn compute_all_alphas(
    store: &MarketStore,
    quotes: &[Option<LiveQuote>; 24],
    intel: &IntelSnapshot,
    genome: &Genome,
    cutoff_ts_ms: Option<i64>,
) -> [AlphaOutput; 24] {
    let mut views_15m = [BarView::default(); NUM_ACTIVE_SWAPS];
    let mut views_1h = [BarView::default(); NUM_ACTIVE_SWAPS];
    let mut views_4h = [BarView::default(); NUM_ACTIVE_SWAPS];
    let mut pre = [PreAsset::default(); NUM_ACTIVE_SWAPS];

    // Pass 1: Zero-copy causal slicing + per-asset multi-horizon base metrics.
    for idx in 0..NUM_ACTIVE_SWAPS {
        let b15 = causal_view(store.bars_15m.get(idx), PERIOD_15M_MS, cutoff_ts_ms);
        let b1h = causal_view(store.bars_1h.get(idx), PERIOD_1H_MS, cutoff_ts_ms);
        let b4h = causal_view(store.bars_4h.get(idx), PERIOD_4H_MS, cutoff_ts_ms);
        let q_opt = resolve_quote(&quotes[idx], cutoff_ts_ms);

        views_15m[idx] = b15;
        views_1h[idx] = b1h;
        views_4h[idx] = b4h;

        let cur_px = resolve_latest_price(&b15, &b1h, &b4h, q_opt);
        if !cur_px.is_finite() || cur_px <= 0.0 {
            pre[idx].rs_rank_24 = idx + 1;
            continue;
        }

        // Only trust 15m bars when their latest closed timestamp is at/newer than 1H!
        let b15_fresh = match (b15.last_close_ts(), b1h.last_close_ts()) {
            (Some(t15), Some(t1)) => t15 >= t1,
            (Some(_), None) => true,
            (None, _) => false,
        };

        let l2_imbalance = q_opt.map(compute_l2_imbalance).unwrap_or(0.0);

        let ref_1h = if b15_fresh && b15.len() >= 5 {
            b15.close[b15.len() - 5]
        } else if b1h.len() >= 2 {
            b1h.close[b1h.len() - 2]
        } else if b1h.len() == 1 {
            b1h.open[0]
        } else if !b15.is_empty() {
            b15.open[0]
        } else {
            cur_px
        };

        let ref_4h = if b1h.len() >= 5 {
            b1h.close[b1h.len() - 5]
        } else if b4h.len() >= 2 {
            b4h.close[b4h.len() - 2]
        } else if b4h.len() == 1 {
            b4h.open[0]
        } else if !b1h.is_empty() {
            b1h.open[0]
        } else {
            cur_px
        };

        // Prefer true causal 24h bar close when fresh bars exist so omitted `open24h` in backtest
        // quotes (which rpc.rs defaults to `lastPx`) never zeroes out `chg_24h_pct`!
        let bar_ts = b1h.last_close_ts().or_else(|| b4h.last_close_ts()).unwrap_or(0);
        let bars_fresh_for_24h = match q_opt {
            Some(q) if q.ts_ms > 0 && bar_ts > 0 => (q.ts_ms - bar_ts).abs() <= 2 * PERIOD_1H_MS,
            _ => true,
        };
        let quote_distinct_open24 = q_opt.and_then(|q| {
            if q.open_24h.is_finite()
                && q.open_24h > 0.0
                && (q.open_24h - cur_px).abs() > cur_px * 1e-7
            {
                Some(q.open_24h)
            } else {
                None
            }
        });

        let ref_24h = if b1h.len() >= 25 && bars_fresh_for_24h {
            b1h.close[b1h.len() - 25]
        } else if b4h.len() >= 7 && bars_fresh_for_24h {
            b4h.close[b4h.len() - 7]
        } else if let Some(o24) = quote_distinct_open24 {
            o24
        } else if b1h.len() >= 25 {
            b1h.close[b1h.len() - 25]
        } else if b4h.len() >= 7 {
            b4h.close[b4h.len() - 7]
        } else if !b4h.is_empty() {
            b4h.open[0]
        } else if !b1h.is_empty() {
            b1h.open[0]
        } else {
            cur_px
        };

        let ref_5d = if b4h.len() > 30 {
            b4h.close[b4h.len() - 31]
        } else if b1h.len() > 120 {
            b1h.close[b1h.len() - 121]
        } else if !b4h.is_empty() {
            b4h.close[0]
        } else if !b1h.is_empty() {
            b1h.close[0]
        } else {
            cur_px
        };

        let chg_1h_pct = pct_change(cur_px, ref_1h);
        let chg_4h_pct = pct_change(cur_px, ref_4h);
        let chg_24h_pct = pct_change(cur_px, ref_24h);
        let ret_5d_pct = pct_change(cur_px, ref_5d);

        let raw_atr_4h = atr_last(b4h.high, b4h.low, b4h.close, 14);
        let raw_atr_1h = atr_last(b1h.high, b1h.low, b1h.close, 14);
        let raw_atr_15m = if raw_atr_1h <= 0.0 && b15_fresh {
            atr_last(b15.high, b15.low, b15.close, 14)
        } else {
            0.0
        };

        let atr_4h = if raw_atr_4h > 0.0 {
            raw_atr_4h
        } else if raw_atr_1h > 0.0 {
            raw_atr_1h * 2.0
        } else if raw_atr_15m > 0.0 {
            raw_atr_15m * 4.0
        } else {
            (cur_px * 0.016).max(1e-8)
        };

        let base_atr_1h = if raw_atr_1h > 0.0 {
            raw_atr_1h
        } else if raw_atr_15m > 0.0 {
            raw_atr_15m * 2.0
        } else {
            (atr_4h * 0.5).max(1e-8)
        };
        let dv = daily_spaced_vol_px(b4h.close, 20);
        let daily_vol_px = if dv > 1e-8 {
            dv.max(0.85 * atr_4h)
        } else {
            (1.65 * atr_4h).max(cur_px * 0.012).max(1e-8)
        };
        let daily_vol_pct = ((daily_vol_px / cur_px) * 100.0).max(0.45);

        // Floor 1H ATR against US overnight/weekend flat-bar volatility collapse!
        let atr_1h = if raw_atr_4h > 0.0 {
            base_atr_1h.max(0.34 * raw_atr_4h).max(0.22 * daily_vol_px)
        } else {
            base_atr_1h.max(0.22 * daily_vol_px)
        };
        let eff_atr_1h = atr_1h.max(cur_px * 0.0020).max(1e-8);

        let atr_comp_1h = if b1h.len() >= 28 {
            let fast = atr_last(b1h.high, b1h.low, b1h.close, 7);
            let slow = atr_last(b1h.high, b1h.low, b1h.close, 42);
            if slow > 1e-12 { fast / slow } else { 1.0 }
        } else {
            1.0
        };
        let atr_comp_4h = if b4h.len() >= 20 {
            let fast = atr_last(b4h.high, b4h.low, b4h.close, 6);
            let slow = atr_last(b4h.high, b4h.low, b4h.close, 28);
            if slow > 1e-12 { fast / slow } else { 1.0 }
        } else {
            1.0
        };

        let er_4h = if b4h.len() >= 4 {
            efficiency_ratio(b4h.close, 12)
        } else if b1h.len() >= 4 {
            efficiency_ratio(b1h.close, 24)
        } else {
            0.5
        };
        let er_1h = if b1h.len() >= 4 {
            efficiency_ratio(b1h.close, 12)
        } else {
            er_4h
        };

        let rsi_1h = if b1h.len() >= 3 {
            rsi_last(b1h.close, 14)
        } else if b4h.len() >= 3 {
            rsi_last(b4h.close, 14)
        } else {
            50.0
        };
        let rsi_1h_prev = if b1h.len() >= 4 {
            rsi_last(&b1h.close[..b1h.len() - 1], 14)
        } else if b4h.len() >= 4 {
            rsi_last(&b4h.close[..b4h.len() - 1], 14)
        } else {
            rsi_1h
        };
        let rsi_4h = if b4h.len() >= 3 {
            rsi_last(b4h.close, 14)
        } else {
            rsi_1h
        };

        let close_loc = latest_close_loc(&b1h, &b4h, &b15, b15_fresh, cur_px);
        let tr_ratio_1h = if b1h.len() >= 2 {
            let i = b1h.len() - 1;
            let tr = (b1h.high[i] - b1h.low[i])
                .abs()
                .max((b1h.high[i] - b1h.close[i - 1]).abs())
                .max((b1h.low[i] - b1h.close[i - 1]).abs());
            (tr / eff_atr_1h).clamp(0.0, 6.0)
        } else {
            1.0
        };

        let ema1h = compute_ema1h_set(b1h.close);
        let ema4h = compute_ema4h_set(b4h.close);

        let rs_score = 0.50 * (chg_24h_pct / daily_vol_pct)
            + 0.30 * (chg_4h_pct / (daily_vol_pct * 0.45))
            + 0.20 * (ret_5d_pct / (daily_vol_pct * 2.24));

        let cs_norm_move = 0.45 * (chg_1h_pct / (daily_vol_pct * 0.25))
            + 0.55 * (chg_4h_pct / (daily_vol_pct * 0.50));

        let mut rv_steps = [0.0; RV_STEPS];
        let mut has_rv_series = false;
        if b1h.len() > RV_STEPS {
            let n1 = b1h.len();
            let start = n1 - 1 - RV_STEPS;
            let step_vol = (eff_atr_1h / cur_px).max(0.0015);
            for k in 0..RV_STEPS {
                let c0 = b1h.close[start + k];
                let c1 = if k + 1 == RV_STEPS {
                    cur_px
                } else {
                    b1h.close[start + k + 1]
                };
                if c0.is_finite() && c1.is_finite() && c0 > 0.0 && c1 > 0.0 {
                    rv_steps[k] = ((c1 - c0) / c0) / step_vol;
                }
            }
            has_rv_series = true;
        }

        let vol_15m = if b15_fresh {
            volume_ratio(b15.vol, 20)
        } else {
            0.0
        };
        let vol_ratio_1h_clean = diurnal_clean_volume_ratio_1h(b1h.vol);
        let vol_ratio_4h_clean = diurnal_clean_volume_ratio_4h(b4h.vol);
        let vol_ratio_max = vol_ratio_1h_clean.max(vol_ratio_4h_clean).max(vol_15m);
        let vol_ratio_3b_1h = max_recent_diurnal_vol_ratio_1h(b1h.vol, 3);

        pre[idx] = PreAsset {
            has_data: true,
            b15_fresh,
            cur_px,
            atr_1h,
            eff_atr_1h,
            atr_4h,
            atr_comp_1h,
            atr_comp_4h,
            er_4h,
            er_1h,
            rsi_1h,
            rsi_1h_prev,
            rsi_4h,
            close_loc,
            tr_ratio_1h,
            daily_vol_px,
            daily_vol_pct,
            chg_1h_pct,
            chg_4h_pct,
            chg_24h_pct,
            l2_imbalance,
            funding_rate: latest_funding_rate(&b1h, &b4h, q_opt),
            oi_delta_4h_pct: latest_oi_delta_4h_pct(&b4h, &b1h),
            vol_ratio_1h: vol_ratio_1h_clean,
            vol_ratio_max,
            vol_ratio_3b_1h,
            ema1h,
            ema4h,
            rs_score,
            rs_rank_24: idx + 1,
            cs_norm_move,
            has_rv_series,
            rv_steps,
        };
    }

    // Pass 2: Cross-sectional 24-asset relative strength ranking (1 = strongest, 24 = weakest).
    let mut order = [0usize; NUM_ACTIVE_SWAPS];
    for (i, slot) in order.iter_mut().enumerate() {
        *slot = i;
    }
    order.sort_unstable_by(|&a, &b| {
        match (pre[a].has_data, pre[b].has_data) {
            (true, false) => return std::cmp::Ordering::Less,
            (false, true) => return std::cmp::Ordering::Greater,
            (false, false) => return a.cmp(&b),
            (true, true) => {}
        }
        pre[b]
            .rs_score
            .total_cmp(&pre[a].rs_score)
            .then_with(|| pre[b].chg_24h_pct.total_cmp(&pre[a].chg_24h_pct))
            .then_with(|| a.cmp(&b))
    });
    for (rank_zero, &asset_idx) in order.iter().enumerate() {
        pre[asset_idx].rs_rank_24 = rank_zero + 1;
    }

    // Pass 3: Cluster peer aggregates for leave-one-out CLUSTER_RV residual z-scores.
    let mut cluster_cs_sum = [0.0; 6];
    let mut cluster_cs_cnt = [0usize; 6];
    let mut cluster_rv_sum = [[0.0; RV_STEPS]; 6];
    let mut cluster_rv_cnt = [0usize; 6];

    for idx in 0..NUM_ACTIVE_SWAPS {
        if !pre[idx].has_data {
            continue;
        }
        let cid = cluster_index(ACTIVE_SWAPS[idx].cluster);
        cluster_cs_sum[cid] += pre[idx].cs_norm_move;
        cluster_cs_cnt[cid] += 1;
        if pre[idx].has_rv_series {
            cluster_rv_cnt[cid] += 1;
            for k in 0..RV_STEPS {
                cluster_rv_sum[cid][k] += pre[idx].rv_steps[k];
            }
        }
    }

    let mut resid_z_all = [0.0; NUM_ACTIVE_SWAPS];
    for idx in 0..NUM_ACTIVE_SWAPS {
        if !pre[idx].has_data {
            continue;
        }
        let cid = cluster_index(ACTIVE_SWAPS[idx].cluster);
        let cs_peers = cluster_cs_cnt[cid];
        if cs_peers >= 2 {
            let peer_cs_mean =
                (cluster_cs_sum[cid] - pre[idx].cs_norm_move) / ((cs_peers - 1) as f64);
            let z_cs = pre[idx].cs_norm_move - peer_cs_mean;

            if pre[idx].has_rv_series && cluster_rv_cnt[cid] >= 2 {
                let rv_peers = (cluster_rv_cnt[cid] - 1) as f64;
                let mut cum_spread = [0.0; RV_STEPS + 1];
                for k in 0..RV_STEPS {
                    let peer_step = (cluster_rv_sum[cid][k] - pre[idx].rv_steps[k]) / rv_peers;
                    cum_spread[k + 1] = cum_spread[k] + (pre[idx].rv_steps[k] - peer_step);
                }
                let z_ts = z_score(&cum_spread, RV_STEPS + 1);
                if z_ts.abs() > 3.2 || z_cs.abs() > 3.2 {
                    resid_z_all[idx] = if z_ts.abs() >= z_cs.abs() { z_ts } else { z_cs };
                } else {
                    resid_z_all[idx] = 0.65 * z_ts + 0.35 * z_cs;
                }
            } else {
                resid_z_all[idx] = z_cs;
            }
        } else if views_1h[idx].len() >= 20 {
            resid_z_all[idx] = z_score(views_1h[idx].close, 20);
        }
    }

    let intel_valid = is_intel_causally_valid(intel, cutoff_ts_ms);
    let sl_mult_1h = if genome.sl_atr_mult_1h.is_finite() && genome.sl_atr_mult_1h > 0.0 {
        genome.sl_atr_mult_1h
    } else {
        2.2
    };

    // Pass 4: Evaluate 5 alphas (3 setup archetypes) and assemble `[AlphaOutput; 24]`.
    std::array::from_fn(|idx| {
        let m = &pre[idx];
        if !m.has_data {
            return AlphaOutput {
                scores: [0.0; NUM_ALPHAS],
                suggested_sl_dist_px: 0.0,
                atr_1h: 0.0,
                atr_4h: 0.0,
                er_4h: 0.0,
                rs_rank_24: m.rs_rank_24,
                chg_1h_pct: 0.0,
                chg_4h_pct: 0.0,
                chg_24h_pct: 0.0,
                l2_imbalance: 0.0,
                rationale: String::from("INSUFFICIENT_BARS"),
            };
        }

        let b15 = &views_15m[idx];
        let b1h = &views_1h[idx];
        let b4h = &views_4h[idx];

        let (mut s0, is_wide_4h_break) = eval_intraday_momentum(b15, b1h, b4h, m);
        let mut s1 = eval_pullback_reclaim(b15, b1h, b4h, m);
        let mut s2 = eval_squeeze_ignition(idx, b15, b1h, b4h, m, intel, intel_valid, genome);
        let s3 = eval_trend_core(b1h, b4h, m);
        let (mut s4, rev_flush_sl_dist) =
            eval_cluster_rv(idx, b15, b1h, b4h, m, resid_z_all[idx], intel, intel_valid);

        // Require confirmed 4H structural bar close (`t4 >= t1`) when 15m micro-bars are absent,
        // preventing premature mid-4H-bar (01:00/02:00/03:00) wick entries and aligning 1-to-1 with `wfo.rs`!
        let awaiting_4h_close = !m.b15_fresh
            && match (b1h.last_close_ts(), b4h.last_close_ts()) {
                (Some(t1), Some(t4)) => t1 > t4,
                _ => false,
            };
        if awaiting_4h_close {
            s0 *= 0.45;
            s1 *= 0.45;
            s2 *= 0.45;
            if s4.abs() > 5.0 {
                s4 *= 0.45;
            }
        }

        let scores = [s0, s1, s2, s3, s4];
        let suggested_sl_dist_px = compute_structural_sl_dist_px(
            m,
            &scores,
            is_wide_4h_break,
            rev_flush_sl_dist,
            sl_mult_1h,
        );
        let rationale = build_plain_rationale(m, &scores, suggested_sl_dist_px);

        AlphaOutput {
            scores,
            suggested_sl_dist_px,
            atr_1h: m.atr_1h,
            atr_4h: m.atr_4h,
            er_4h: m.er_4h,
            rs_rank_24: m.rs_rank_24,
            chg_1h_pct: m.chg_1h_pct,
            chg_4h_pct: m.chg_4h_pct,
            chg_24h_pct: m.chg_24h_pct,
            l2_imbalance: m.l2_imbalance,
            rationale,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::MarketStore;
    use crate::types::{BarRecord, BarSeries, Genome, IntelSnapshot, LiveQuote, NUM_ACTIVE_SWAPS};

    fn empty_store() -> MarketStore {
        let mk = |period_ms: i64| -> Vec<BarSeries> {
            (0..NUM_ACTIVE_SWAPS)
                .map(|_| BarSeries {
                    period_ms,
                    ..BarSeries::default()
                })
                .collect()
        };
        MarketStore {
            bars_15m: mk(PERIOD_15M_MS),
            bars_1h: mk(PERIOD_1H_MS),
            bars_4h: mk(PERIOD_4H_MS),
        }
    }

    fn build_flat_background_store(anchor_end_ms: i64) -> MarketStore {
        let mut store = empty_store();
        // Deliberately keep bars_15m 100% EMPTY to verify full 1H+4H historical capability!
        for idx in 0..NUM_ACTIVE_SWAPS {
            let base_px = 100.0 + (idx as f64) * 2.0;
            let mut recs_4h = Vec::with_capacity(80);
            for i in 0..80 {
                let ts = anchor_end_ms - ((80 - i) as i64) * PERIOD_4H_MS;
                let drift = 0.001 * ((i as f64 + idx as f64).sin());
                let o = base_px * (1.0 + drift);
                let c = base_px * (1.0 - drift * 0.5);
                recs_4h.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: o.max(c) * 1.004,
                    low: o.min(c) * 0.996,
                    close: c,
                    vol: 1_000.0,
                    oi_usd: 25_000_000.0,
                    funding_rate: 0.00002,
                });
            }
            store.bars_4h[idx] = BarSeries::from_records(PERIOD_4H_MS, &recs_4h);

            let mut recs_1h = Vec::with_capacity(160);
            for i in 0..160 {
                let ts = anchor_end_ms - ((160 - i) as i64) * PERIOD_1H_MS;
                let drift = 0.0008 * ((i as f64 * 0.7 + idx as f64).cos());
                let o = base_px * (1.0 + drift);
                let c = base_px * (1.0 - drift * 0.5);
                recs_1h.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: o.max(c) * 1.0025,
                    low: o.min(c) * 0.9975,
                    close: c,
                    vol: 500.0,
                    oi_usd: 25_000_000.0,
                    funding_rate: 0.00002,
                });
            }
            store.bars_1h[idx] = BarSeries::from_records(PERIOD_1H_MS, &recs_1h);
        }
        store
    }

    #[test]
    fn test_strict_zero_lookahead_cutoff_invariance() {
        let cutoff_ms = 1_795_000_000_000_i64;
        let truncated = build_flat_background_store(cutoff_ms);
        let mut with_future = truncated.clone();

        // Append massive future shock bars (+80% / -60%) strictly after `cutoff_ms` across all timeframes.
        for idx in 0..NUM_ACTIVE_SWAPS {
            for step in 0..12 {
                let ts4 = cutoff_ms + (step as i64) * PERIOD_4H_MS; // closes at cutoff + (step+1)*4H > cutoff
                let shock = if idx % 2 == 0 { 185.0 } else { 35.0 };
                with_future.bars_4h[idx].ts_ms.push(ts4);
                with_future.bars_4h[idx].open.push(shock);
                with_future.bars_4h[idx].high.push(shock * 1.10);
                with_future.bars_4h[idx].low.push(shock * 0.90);
                with_future.bars_4h[idx].close.push(shock);
                with_future.bars_4h[idx].vol.push(99_000.0);
                with_future.bars_4h[idx].oi_usd.push(999_000_000.0);
                with_future.bars_4h[idx].funding_rate.push(-0.005);

                let ts1 = cutoff_ms + (step as i64) * PERIOD_1H_MS;
                with_future.bars_1h[idx].ts_ms.push(ts1);
                with_future.bars_1h[idx].open.push(shock);
                with_future.bars_1h[idx].high.push(shock * 1.05);
                with_future.bars_1h[idx].low.push(shock * 0.95);
                with_future.bars_1h[idx].close.push(shock);
                with_future.bars_1h[idx].vol.push(88_000.0);
                with_future.bars_1h[idx].oi_usd.push(999_000_000.0);
                with_future.bars_1h[idx].funding_rate.push(-0.005);
            }
        }

        // Also pass future quotes (ts_ms > cutoff_ms) and future intel (generated_at_ms > cutoff_ms + 1h)
        let no_quotes: [Option<LiveQuote>; 24] = std::array::from_fn(|_| None);
        let future_quotes: [Option<LiveQuote>; 24] = std::array::from_fn(|i| {
            Some(LiveQuote {
                inst_id: ACTIVE_SWAPS[i].inst_id.to_string(),
                bid1: 999.0,
                ask1: 1000.0,
                mark_px: 999.5,
                last_px: 999.5,
                open_24h: 500.0,
                funding_rate: -0.008,
                ts_ms: cutoff_ms + 60_000, // 1 minute in the future -> MUST be rejected!
                ..LiveQuote::default()
            })
        });
        let mut future_intel = IntelSnapshot::default();
        future_intel.generated_at_ms = cutoff_ms + 3_600_000;
        future_intel.fear_greed = 8.0;
        future_intel.assets[0].smart_money_long_pct = 92.0;

        let genome = Genome::default();
        let out_trunc = compute_all_alphas(
            &truncated,
            &no_quotes,
            &IntelSnapshot::default(),
            &genome,
            Some(cutoff_ms),
        );
        let out_future = compute_all_alphas(
            &with_future,
            &future_quotes,
            &future_intel,
            &genome,
            Some(cutoff_ms),
        );

        for idx in 0..NUM_ACTIVE_SWAPS {
            assert_eq!(out_trunc[idx].scores, out_future[idx].scores);
            assert_eq!(
                out_trunc[idx].suggested_sl_dist_px,
                out_future[idx].suggested_sl_dist_px
            );
            assert_eq!(out_trunc[idx].rs_rank_24, out_future[idx].rs_rank_24);
            assert_eq!(out_trunc[idx].chg_24h_pct, out_future[idx].chg_24h_pct);
            assert_eq!(out_trunc[idx].rationale, out_future[idx].rationale);
        }
    }

    #[test]
    fn test_all_three_archetypes_fire_on_1h_4h_without_15m_and_no_already_rose_ban() {
        let cutoff_ms = 1_795_000_000_000_i64;
        let mut store = build_flat_background_store(cutoff_ms);
        assert!(store.bars_15m.iter().all(|s| s.is_empty()));

        // 1. Asset 8 (NVDA): BREAKOUT Long out of tight 1H/4H range with 2.4x volume surge
        {
            let mut r4 = Vec::new();
            let mut px = 120.0;
            for i in 0..80 {
                let ts = cutoff_ms - ((80 - i) as i64) * PERIOD_4H_MS;
                let step = if i < 79 { 0.0005 * ((i as f64).sin()) } else { 0.032 };
                let o = px;
                let c = o * (1.0 + step);
                let hi = if i < 79 { o.max(c) * 1.003 } else { c * 1.002 };
                let lo = o.min(c) * 0.997;
                px = c;
                r4.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: hi,
                    low: lo,
                    close: c,
                    vol: if i == 79 { 2_800.0 } else { 1_000.0 },
                    oi_usd: if i == 79 { 55_000_000.0 } else { 50_000_000.0 },
                    funding_rate: 0.0,
                });
            }
            store.bars_4h[8] = BarSeries::from_records(PERIOD_4H_MS, &r4);

            let mut r1 = Vec::new();
            let mut px1 = 120.0;
            for i in 0..160 {
                let ts = cutoff_ms - ((160 - i) as i64) * PERIOD_1H_MS;
                let step = if i < 159 { 0.0003 * ((i as f64).sin()) } else { 0.028 };
                let o = px1;
                let c = o * (1.0 + step);
                let hi = if i < 159 { o.max(c) * 1.0018 } else { c * 1.001 };
                let lo = o.min(c) * 0.9982;
                px1 = c;
                r1.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: hi,
                    low: lo,
                    close: c,
                    vol: if i == 159 { 1_800.0 } else { 600.0 },
                    oi_usd: if i == 159 { 55_000_000.0 } else { 50_000_000.0 },
                    funding_rate: 0.0,
                });
            }
            store.bars_1h[8] = BarSeries::from_records(PERIOD_1H_MS, &r1);
        }

        // 2. Asset 10 (MSTR): CONTINUATION Long that ALREADY ROSE +13.5% in 24h (> 7.5% V9 cap!)
        //    with high-vol 4H swings so structural stop naturally lands > 4.2% (< 5x leverage tier!).
        {
            let mut r4 = Vec::new();
            let mut px = 200.0;
            for i in 0..80 {
                let ts = cutoff_ms - ((80 - i) as i64) * PERIOD_4H_MS;
                let step = if i < 50 { 0.004 } else { 0.021 };
                let o = px;
                let c = o * (1.0 + step);
                let hi = c * 1.015;
                let lo = o * 0.985; // ~3.5%+ 4H true range -> wide swing structure
                px = c;
                r4.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: hi,
                    low: lo,
                    close: c,
                    vol: 1_500.0,
                    oi_usd: 80_000_000.0,
                    funding_rate: 0.00005,
                });
            }
            store.bars_4h[10] = BarSeries::from_records(PERIOD_4H_MS, &r4);

            let mut r1 = Vec::new();
            let start_1h_px = px / 1.48;
            let mut p1 = start_1h_px;
            for i in 0..160 {
                let ts = cutoff_ms - ((160 - i) as i64) * PERIOD_1H_MS;
                // Gentle 2-bar shallow pause at 157..158 then clean continuation bar at 159 (no RSI>88 blow-off)
                let step = match i {
                    157 | 158 => -0.0045,
                    159 => 0.014,
                    _ if i >= 135 => 0.0058, // ~+14% over 24h!
                    _ => 0.0018,
                };
                let o = p1;
                let c = o * (1.0 + step);
                p1 = c;
                r1.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: o.max(c) * 1.004,
                    low: o.min(c) * 0.996,
                    close: c,
                    vol: 900.0,
                    oi_usd: 80_000_000.0,
                    funding_rate: 0.00005,
                });
            }
            store.bars_1h[10] = BarSeries::from_records(PERIOD_1H_MS, &r1);
        }

        // 3. Asset 2 (SOL): REVERSAL Long after sharp -11% capitulation flush (-2.8 sigma) + 1H bullish reclaim
        {
            let mut r4 = Vec::new();
            let mut px = 180.0;
            for i in 0..80 {
                let ts = cutoff_ms - ((80 - i) as i64) * PERIOD_4H_MS;
                let step = if i < 74 {
                    0.0
                } else if i < 79 {
                    -0.026
                } else {
                    0.012
                };
                let o = px;
                let c = o * (1.0 + step);
                px = c;
                r4.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: o.max(c) * 1.005,
                    low: o.min(c) * 0.993,
                    close: c,
                    vol: if i >= 77 { 3_200.0 } else { 1_000.0 },
                    oi_usd: 60_000_000.0,
                    funding_rate: -0.00012,
                });
            }
            store.bars_4h[2] = BarSeries::from_records(PERIOD_4H_MS, &r4);

            let mut r1 = Vec::new();
            let mut p1 = 180.0;
            for i in 0..160 {
                let ts = cutoff_ms - ((160 - i) as i64) * PERIOD_1H_MS;
                let step = if i < 148 {
                    0.0002 * ((i as f64).sin())
                } else if i < 159 {
                    -0.0115 // 11 hours of sharp washout -> RSI < 22, z < -2.5
                } else {
                    0.0185 // Strong 1H bullish reclaim candle off capitulation low!
                };
                let o = p1;
                let c = o * (1.0 + step);
                p1 = c;
                r1.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: if i == 159 { c * 1.001 } else { o.max(c) * 1.002 },
                    low: if i == 158 { c * 0.992 } else { o.min(c) * 0.998 },
                    close: c,
                    vol: if i >= 157 { 2_400.0 } else { 600.0 },
                    oi_usd: 60_000_000.0,
                    funding_rate: -0.00012,
                });
            }
            store.bars_1h[2] = BarSeries::from_records(PERIOD_1H_MS, &r1);
        }

        let quotes: [Option<LiveQuote>; 24] = std::array::from_fn(|_| None);
        let genome = Genome::default();
        let out = compute_all_alphas(
            &store,
            &quotes,
            &IntelSnapshot::default(),
            &genome,
            Some(cutoff_ms),
        );

        // Verify NVDA BREAKOUT fires strongly on 1H+4H without 15m, with tight stop (<= 4.0% -> 5x tier)
        let nvda = &out[8];
        assert!(
            nvda.scores[0] >= 11.0 || nvda.scores[2] >= 10.0,
            "NVDA breakout expected strong score, got {:?}",
            nvda.scores
        );
        let nvda_px = store.bars_1h[8].close.last().copied().unwrap();
        let nvda_sl_pct = nvda.suggested_sl_dist_px / nvda_px;
        assert!(
            (0.013..=0.040).contains(&nvda_sl_pct),
            "NVDA tight breakout stop expected in 1.3%..4.0% (5x tier), got {:.4}",
            nvda_sl_pct
        );

        // Verify MSTR CONTINUATION is NOT penalized despite chg_24h > +11% (> 7.5% V9 cap),
        // AND gets a wider swing stop (> 4.2% -> < 5x leverage tier)!
        let mstr = &out[10];
        assert!(
            mstr.chg_24h_pct > 10.0,
            "Expected MSTR chg_24h > 10%, got {:.2}%",
            mstr.chg_24h_pct
        );
        assert!(
            mstr.scores[3] >= 12.0 && mstr.scores[1] >= 10.0,
            "MSTR continuation must NOT be damped for already rising: scores={:?}",
            mstr.scores
        );
        let mstr_px = store.bars_1h[10].close.last().copied().unwrap();
        let mstr_sl_pct = mstr.suggested_sl_dist_px / mstr_px;
        assert!(
            mstr_sl_pct > 0.042 && mstr_sl_pct <= 0.090,
            "MSTR high-vol 4H swing stop expected in 4.2%..9.0% (<5x tier), got {:.4}",
            mstr_sl_pct
        );

        // Verify SOL REVERSAL fires strongly positive after washout even when er_4h >= 0.38!
        let sol = &out[2];
        assert!(
            sol.scores[4] >= 11.5,
            "SOL capitulation reversal expected strong positive CLUSTER_RV score, got {:?}",
            sol.scores
        );
        assert!(sol.rationale.contains("[REVERSAL]"));
    }

    #[test]
    fn test_bidirectional_short_three_archetypes_on_1h_4h_without_15m_and_no_already_fell_ban() {
        let cutoff_ms = 1_795_000_000_000_i64;
        let mut store = build_flat_background_store(cutoff_ms);
        assert!(store.bars_15m.iter().all(|s| s.is_empty()));

        // 1. Asset 16 (AAPL): BREAKOUT Short out of tight 1H/4H range with 2.8x volume surge
        {
            let mut r4 = Vec::new();
            let mut px = 220.0;
            for i in 0..80 {
                let ts = cutoff_ms - ((80 - i) as i64) * PERIOD_4H_MS;
                let step = if i < 79 { 0.0005 * ((i as f64).sin()) } else { -0.032 };
                let o = px;
                let c = o * (1.0 + step);
                let hi = o.max(c) * 1.003;
                let lo = if i < 79 { o.min(c) * 0.997 } else { c * 0.998 };
                px = c;
                r4.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: hi,
                    low: lo,
                    close: c,
                    vol: if i == 79 { 2_800.0 } else { 1_000.0 },
                    oi_usd: if i == 79 { 55_000_000.0 } else { 50_000_000.0 },
                    funding_rate: 0.0,
                });
            }
            store.bars_4h[16] = BarSeries::from_records(PERIOD_4H_MS, &r4);

            let mut r1 = Vec::new();
            let mut px1 = 220.0;
            for i in 0..160 {
                let ts = cutoff_ms - ((160 - i) as i64) * PERIOD_1H_MS;
                let step = if i < 159 { 0.0003 * ((i as f64).cos()) } else { -0.022 };
                let o = px1;
                let c = o * (1.0 + step);
                let hi = o.max(c) * 1.002;
                let lo = if i < 159 { o.min(c) * 0.998 } else { c * 0.999 };
                px1 = c;
                r1.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: hi,
                    low: lo,
                    close: c,
                    vol: if i == 159 { 2_800.0 } else { 600.0 },
                    oi_usd: if i == 159 { 55_000_000.0 } else { 50_000_000.0 },
                    funding_rate: 0.0,
                });
            }
            store.bars_1h[16] = BarSeries::from_records(PERIOD_1H_MS, &r1);
        }

        // 2. Asset 23 (COIN): Strong High-Vol CONTINUATION Short that ALREADY fell > -11% in 24h + 1H bounce rejection
        {
            let mut r4 = Vec::new();
            let mut px = 260.0;
            for i in 0..80 {
                let ts = cutoff_ms - ((80 - i) as i64) * PERIOD_4H_MS;
                let step = if i < 50 { -0.004 } else { -0.021 };
                let o = px;
                let c = o * (1.0 + step);
                px = c;
                r4.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: o * 1.015,
                    low: c * 0.985,
                    close: c,
                    vol: 1_800.0,
                    oi_usd: 80_000_000.0,
                    funding_rate: -0.00004,
                });
            }
            store.bars_4h[23] = BarSeries::from_records(PERIOD_4H_MS, &r4);

            let mut r1 = Vec::new();
            let mut p1 = px / 0.69;
            for i in 0..160 {
                let ts = cutoff_ms - ((160 - i) as i64) * PERIOD_1H_MS;
                let step = match i {
                    157 | 158 => 0.0045,
                    159 => -0.014,
                    _ if i >= 135 => -0.0058, // ~-13% over 24h!
                    _ => -0.0018,
                };
                let o = p1;
                let c = o * (1.0 + step);
                p1 = c;
                r1.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: o.max(c) * 1.004,
                    low: o.min(c) * 0.996,
                    close: c,
                    vol: if i == 159 { 1_300.0 } else { 900.0 },
                    oi_usd: 80_000_000.0,
                    funding_rate: -0.00004,
                });
            }
            store.bars_1h[23] = BarSeries::from_records(PERIOD_1H_MS, &r1);
        }

        // 3. Asset 1 (ETH): REVERSAL Short after sharp +12% climax blow-off (+2.8 sigma) + 1H bearish rejection candle
        {
            let mut r4 = Vec::new();
            let mut px = 2_400.0;
            for i in 0..80 {
                let ts = cutoff_ms - ((80 - i) as i64) * PERIOD_4H_MS;
                let step = if i < 74 {
                    0.0
                } else if i < 79 {
                    0.026
                } else {
                    -0.012
                };
                let o = px;
                let c = o * (1.0 + step);
                px = c;
                r4.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: o.max(c) * 1.007,
                    low: o.min(c) * 0.995,
                    close: c,
                    vol: if i >= 77 { 3_200.0 } else { 1_000.0 },
                    oi_usd: 90_000_000.0,
                    funding_rate: 0.00032,
                });
            }
            store.bars_4h[1] = BarSeries::from_records(PERIOD_4H_MS, &r4);

            let mut r1 = Vec::new();
            let mut p1 = 2_400.0;
            for i in 0..160 {
                let ts = cutoff_ms - ((160 - i) as i64) * PERIOD_1H_MS;
                let step = if i < 148 {
                    0.0002 * ((i as f64).sin())
                } else if i < 159 {
                    0.0118 // 11 hours of vertical blow-off -> RSI > 78, z > +2.5
                } else {
                    -0.0185 // Strong 1H bearish rejection candle off climax high!
                };
                let o = p1;
                let c = o * (1.0 + step);
                p1 = c;
                r1.push(BarRecord {
                    ts_ms: ts,
                    open: o,
                    high: if i == 158 { c * 1.008 } else { o.max(c) * 1.002 },
                    low: if i == 159 { c * 0.999 } else { o.min(c) * 0.998 },
                    close: c,
                    vol: if i >= 157 { 2_400.0 } else { 600.0 },
                    oi_usd: 90_000_000.0,
                    funding_rate: 0.00032,
                });
            }
            store.bars_1h[1] = BarSeries::from_records(PERIOD_1H_MS, &r1);
        }

        let quotes: [Option<LiveQuote>; 24] = std::array::from_fn(|_| None);
        let genome = Genome::default();
        let out = compute_all_alphas(
            &store,
            &quotes,
            &IntelSnapshot::default(),
            &genome,
            Some(cutoff_ms),
        );

        let aapl = &out[16];
        assert!(
            aapl.scores[0] <= -11.0 || aapl.scores[2] <= -10.0,
            "AAPL short breakout expected strong negative score, got {:?}",
            aapl.scores
        );
        let aapl_px = store.bars_1h[16].close.last().copied().unwrap();
        let aapl_sl_pct = aapl.suggested_sl_dist_px / aapl_px;
        assert!(
            (0.015..=0.040).contains(&aapl_sl_pct),
            "AAPL tight short breakout stop expected in 1.5%..4.0% (5x tier), got {:.4}",
            aapl_sl_pct
        );

        let coin = &out[23];
        assert!(
            coin.chg_24h_pct < -10.0,
            "Expected COIN chg_24h < -10%, got {:.2}%",
            coin.chg_24h_pct
        );
        assert!(
            coin.scores[3] <= -12.0 && coin.scores[1] <= -10.0,
            "COIN short continuation must NOT be damped for already falling: scores={:?}",
            coin.scores
        );
        let coin_px = store.bars_1h[23].close.last().copied().unwrap();
        let coin_sl_pct = coin.suggested_sl_dist_px / coin_px;
        assert!(
            (0.040..=0.090).contains(&coin_sl_pct),
            "COIN high-vol 4H swing short stop expected in 4.0%..9.0% (<5x tier), got {:.4}",
            coin_sl_pct
        );

        let eth = &out[1];
        assert!(
            eth.scores[4] <= -11.5,
            "ETH climax blow-off short reversal expected strong negative CLUSTER_RV score, got {:?}",
            eth.scores
        );
        assert!(eth.rationale.contains("[REVERSAL]"));
    }
}
