// 📡 free trading signals — daily picks: https://194-242-56-10.sslip.io/m/gh
//! V10 Position Management & Exit Engine (Section 3.2 of `docs/V10_REQUIREMENTS.md`):
//! - Hard ban on midway partial position reductions (`ExitActionKind::PartialClose` is NEVER emitted under any profile).
//! - Immutable `initial_risk_dist_px` R-accounting with Genome-driven monotonic trailing SL & BE+ stepped profit locks.
//! - NYSE / Metals pre-close (`15:30–16:00 ET`) & Friday pre-weekend gap protection.
//! - Proactive Admit-Wrong `100%` `FullClose` exits:
//!   1. `ADMIT_WRONG_STRUCTURE_BREAK` (confirmed `1H`/`4H` structure break while underwater `<= genome.invalidation_r`)
//!   2. `ADMIT_WRONG_THESIS_INVALIDATED` (composite alpha reversal `<= -7.5` before reaching `BE`)
//!   3. `ADMIT_WRONG_TIME_STALL` (held `>= genome.stall_bars_4h * 4H` without expected progress or underwater with fading momentum)
//! - Emergency `20.0%` MaxDD `100%` flatten (`DD_20PCT_EMERGENCY_FLATTEN`).

use crate::regime::RegimeSummary;
use crate::storage::MarketStore;
use crate::types::{
    find_instrument, AccountState, AlphaOutput, AssetGroup, BarSeries, ExitAction, ExitActionKind,
    ExitProfile, Genome, OpenPosition, Side, MAX_DRAWDOWN_HALT_PCT, NUM_ALPHAS,
};

const HOUR_MS: i64 = 3_600_000;
const FOUR_HOUR_MS: i64 = 14_400_000;
const REAL_EPOCH_FLOOR_MS: i64 = 315_360_000_000; // ~1980-01-01 UTC; distinguishes synthetic t=0 tests from unset opened_at_ms=0
const BOUNDARY_EPS: f64 = 1e-9;

/// Minimum round-trip taker fee (`0.10%`) + adverse stop slippage (`0.05%`) buffer = `15 bps`
/// so `BE+` stops always clear fees and qualify as zero-risk in portfolio open-risk accounting.
const MIN_BE_FEE_SLIP_PCT: f64 = 0.0015;

#[inline]
fn px_at_r(entry_px: f64, side: Side, r_unit: f64, target_r: f64) -> f64 {
    entry_px + side.sign() * target_r * r_unit
}

#[inline]
fn scale_ticks_to_px(ticks: f64, tick_sz: f64) -> f64 {
    let inv = 1.0 / tick_sz;
    let inv_round = inv.round();
    if inv_round >= 1.0 && (inv - inv_round).abs() <= 1e-6 * inv_round {
        ticks / inv_round
    } else {
        ticks * tick_sz
    }
}

#[inline]
fn floor_to_tick(px: f64, tick_sz: f64) -> f64 {
    if !px.is_finite() || tick_sz <= 0.0 || !tick_sz.is_finite() {
        return px;
    }
    let ticks = (px / tick_sz + 1e-9).floor();
    scale_ticks_to_px(ticks, tick_sz)
}

#[inline]
fn ceil_to_tick(px: f64, tick_sz: f64) -> f64 {
    if !px.is_finite() || tick_sz <= 0.0 || !tick_sz.is_finite() {
        return px;
    }
    let ticks = (px / tick_sz - 1e-9).ceil();
    scale_ticks_to_px(ticks, tick_sz)
}

#[inline]
fn round_to_tick(px: f64, tick_sz: f64) -> f64 {
    if !px.is_finite() || tick_sz <= 0.0 || !tick_sz.is_finite() {
        return px;
    }
    let ticks = (px / tick_sz).round();
    scale_ticks_to_px(ticks, tick_sz)
}

#[inline]
fn is_safe_side_of_mark(side: Side, sl_px: f64, mark_px: f64, tick_sz: f64) -> bool {
    if !sl_px.is_finite() || sl_px <= 0.0 || !mark_px.is_finite() || mark_px <= 0.0 {
        return false;
    }
    let min_buf = 2.0 * tick_sz;
    let eps = 1e-9 * tick_sz.max(1e-8);
    match side {
        Side::Long => sl_px <= mark_px - min_buf + eps,
        Side::Short => sl_px >= mark_px + min_buf - eps,
    }
}

#[inline]
fn compute_hold_hours(now_ms: i64, opened_at_ms: i64) -> f64 {
    if opened_at_ms > 0 {
        if now_ms > opened_at_ms {
            (now_ms - opened_at_ms) as f64 / (HOUR_MS as f64)
        } else {
            0.0
        }
    } else if opened_at_ms == 0 && now_ms > 0 && now_ms < REAL_EPOCH_FLOOR_MS {
        now_ms as f64 / (HOUR_MS as f64)
    } else {
        0.0
    }
}

/// Computes active market hold hours, excluding closed weekend hours (`Sat 00:00 UTC .. Sun 23:00 UTC`)
/// for `UsEquity` and `Metals` so Friday entries are not falsely time-stalled over the weekend.
fn compute_active_market_hold_hours(
    now_ms: i64,
    opened_at_ms: i64,
    asset_group: Option<AssetGroup>,
) -> f64 {
    let raw_hours = compute_hold_hours(now_ms, opened_at_ms);
    if raw_hours <= 0.0
        || opened_at_ms < REAL_EPOCH_FLOOR_MS
        || now_ms <= opened_at_ms
        || !matches!(asset_group, Some(AssetGroup::UsEquity | AssetGroup::Metals))
    {
        return raw_hours;
    }

    // Step in 1-hour slices (bounded to <= 720 slices; typical hold is 1..96h) to subtract Sat 00:00..Sun 23:00 UTC.
    let span_ms = now_ms - opened_at_ms;
    if span_ms > 30 * 24 * HOUR_MS {
        return raw_hours * (121.0 / 168.0);
    }
    let mut cur = opened_at_ms;
    let mut active_ms: i64 = 0;
    while cur < now_ms {
        let next = (cur + HOUR_MS).min(now_ms);
        let mid_sec = ((cur + next) / 2).div_euclid(1000);
        let utc_days = mid_sec.div_euclid(86_400);
        let utc_wday = (utc_days + 4).rem_euclid(7); // 0 = Sun, 6 = Sat
        let utc_hour = (mid_sec.rem_euclid(86_400)) / 3600;
        let is_weekend_closed = utc_wday == 6 || (utc_wday == 0 && utc_hour < 23);
        if !is_weekend_closed {
            active_ms += next - cur;
        }
        cur = next;
    }
    (active_ms as f64) / (HOUR_MS as f64)
}

#[inline]
fn effective_account_dd_pct(account: &AccountState) -> f64 {
    if !account.twr_dd_pct.is_finite() {
        return f64::INFINITY;
    }
    let nav_dd = if account.peak_unit_nav.is_finite()
        && account.peak_unit_nav > 0.0
        && account.unit_nav.is_finite()
        && account.unit_nav > 0.0
        && account.peak_unit_nav > account.unit_nav
    {
        ((account.peak_unit_nav - account.unit_nav) / account.peak_unit_nav) * 100.0
    } else {
        0.0
    };
    account.twr_dd_pct.max(0.0).max(nav_dd)
}

fn composite_alpha_forecast(alpha: &AlphaOutput, genome: &Genome) -> f64 {
    let mut weighted = 0.0;
    let mut w_sum = 0.0;
    for i in 0..NUM_ALPHAS {
        let w = if genome.weights[i].is_finite() {
            genome.weights[i].max(0.0)
        } else {
            0.0
        };
        let s = if alpha.scores[i].is_finite() {
            alpha.scores[i].clamp(-20.0, 20.0)
        } else {
            0.0
        };
        weighted += w * s;
        w_sum += w;
    }
    if w_sum > 1e-9 {
        (weighted / w_sum).clamp(-20.0, 20.0)
    } else {
        let mut s_sum = 0.0;
        for i in 0..NUM_ALPHAS {
            if alpha.scores[i].is_finite() {
                s_sum += alpha.scores[i].clamp(-20.0, 20.0);
            }
        }
        (s_sum / (NUM_ALPHAS as f64)).clamp(-20.0, 20.0)
    }
}

/// Strictly causal closed-bar count (`ts_ms + period_ms <= cutoff_ms`).
/// Never returns future bars when `cutoff_ms <= 0` (returns `0` closed bars).
fn closed_bar_count(series: &BarSeries, default_period_ms: i64, cutoff_ms: i64) -> (usize, i64) {
    let n = series
        .ts_ms
        .len()
        .min(series.high.len())
        .min(series.low.len())
        .min(series.close.len());
    let period = if series.period_ms > 0 {
        series.period_ms
    } else {
        default_period_ms
    };
    if n == 0 || cutoff_ms <= 0 {
        return (0, period);
    }
    let end = series.ts_ms[..n].partition_point(|&ts| ts.saturating_add(period) <= cutoff_ms);
    (end, period)
}

fn fallback_atr_from_series(series: &BarSeries, now_ms: i64, period: usize) -> f64 {
    let (closed_end, _) = closed_bar_count(series, HOUR_MS, now_ms);
    if closed_end == 0 || period == 0 {
        return 0.0;
    }
    let start = closed_end.saturating_sub(period);
    let mut tr_sum = 0.0;
    let mut count = 0usize;
    for i in start..closed_end {
        let h = series.high[i];
        let l = series.low[i];
        if !h.is_finite() || !l.is_finite() || h < l {
            continue;
        }
        let tr = if i > 0 && series.close[i - 1].is_finite() {
            let pc = series.close[i - 1];
            (h - l).max((h - pc).abs()).max((l - pc).abs())
        } else {
            h - l
        };
        if tr.is_finite() && tr > 0.0 {
            tr_sum += tr;
            count += 1;
        }
    }
    if count > 0 {
        tr_sum / (count as f64)
    } else {
        0.0
    }
}

fn resolve_atr_1h(
    inst_idx: Option<usize>,
    alphas: &[AlphaOutput; 24],
    store: &MarketStore,
    now_ms: i64,
    r_unit: f64,
    genome: &Genome,
) -> (f64, f64) {
    let mut real_atr = 0.0;
    if let Some(idx) = inst_idx {
        if idx < alphas.len() {
            let a1 = alphas[idx].atr_1h;
            if a1.is_finite() && a1 > 0.0 {
                real_atr = a1;
            }
        }
        if real_atr <= 0.0 {
            if let Some(s1) = store.bars_1h.get(idx) {
                real_atr = fallback_atr_from_series(s1, now_ms, 14);
            }
        }
        if real_atr <= 0.0 && idx < alphas.len() {
            let a4 = alphas[idx].atr_4h;
            if a4.is_finite() && a4 > 0.0 {
                real_atr = 0.5 * a4;
            }
        }
    }
    let mult = if genome.sl_atr_mult_1h.is_finite() && genome.sl_atr_mult_1h >= 0.5 {
        genome.sl_atr_mult_1h
    } else {
        2.2
    };
    let eff_atr = if real_atr > 0.0 {
        real_atr
    } else {
        (r_unit / mult).max(1e-8)
    };
    (real_atr, eff_atr)
}

fn swing_extreme(series: &BarSeries, start: usize, end: usize, side: Side) -> Option<f64> {
    if end <= start {
        return None;
    }
    match side {
        Side::Long => {
            let mut min_low = f64::INFINITY;
            for &v in &series.low[start..end] {
                if v.is_finite() && v > 0.0 && v < min_low {
                    min_low = v;
                }
            }
            if min_low.is_finite() {
                Some(min_low)
            } else {
                None
            }
        }
        Side::Short => {
            let mut max_high = f64::NEG_INFINITY;
            for &v in &series.high[start..end] {
                if v.is_finite() && v > 0.0 && v > max_high {
                    max_high = v;
                }
            }
            if max_high.is_finite() && max_high > 0.0 {
                Some(max_high)
            } else {
                None
            }
        }
    }
}

#[inline]
fn broke_swing(side: Side, close_px: f64, swing_px: f64) -> bool {
    if !close_px.is_finite() || close_px <= 0.0 {
        return false;
    }
    match side {
        Side::Long => close_px < swing_px,
        Side::Short => close_px > swing_px,
    }
}

fn check_structural_invalidation(
    pos: &OpenPosition,
    r_unit: f64,
    invalidation_r: f64,
    now_ms: i64,
    inst_idx: Option<usize>,
    store: &MarketStore,
) -> Option<&'static str> {
    let idx = inst_idx?;
    let side_sign = pos.side.sign();

    let mut pre_4h_swing: Option<f64> = None;
    let mut has_any_4h = false;

    // 1. Check causally closed 4H bars (`ts + 4H <= now_ms`)
    if let Some(s4) = store.bars_4h.get(idx) {
        let (closed_end, period_4h) = closed_bar_count(s4, FOUR_HOUR_MS, now_ms);
        if closed_end > 0 {
            has_any_4h = true;
            let pre_end = if pos.opened_at_ms > 0 {
                s4.ts_ms[..closed_end]
                    .partition_point(|&ts| ts.saturating_add(period_4h) <= pos.opened_at_ms)
            } else {
                0
            };
            if pre_end >= 1 {
                let pre_start = pre_end.saturating_sub(12);
                pre_4h_swing = swing_extreme(s4, pre_start, pre_end, pos.side);
            }

            if closed_end > pre_end {
                let post_4h_bars = closed_end - pre_end;
                let latest_close = s4.close[closed_end - 1];

                // Rule 4H-A: Confirmed post-entry 4H close broke pre-entry 12-bar structural swing support/resistance
                if let Some(swing_px) = pre_4h_swing {
                    if broke_swing(pos.side, latest_close, swing_px) {
                        return Some("4h_swing_break");
                    }
                }

                // Rule 4H-B: 2 consecutive POST-ENTRY confirmed 4H closes <= genome.invalidation_r
                // (strictly `post_4h_bars >= 2` so pre-entry breakout bars are never counted!)
                if post_4h_bars >= 2 && closed_end >= 2 {
                    let prev_close = s4.close[closed_end - 2];
                    if prev_close.is_finite() && latest_close.is_finite() {
                        let r_prev = side_sign * (prev_close - pos.entry_px) / r_unit;
                        let r_last = side_sign * (latest_close - pos.entry_px) / r_unit;
                        if r_prev <= invalidation_r + BOUNDARY_EPS
                            && r_last <= invalidation_r + BOUNDARY_EPS
                        {
                            return Some("2x_4h_below_invalidation_r");
                        }
                    }
                }
            }
        }
    }

    // 2. Fallback to causally closed 1H bars ONLY when 4H history is unavailable (`!has_any_4h`),
    // matching `wfo.rs` 4H structural horizon and preventing 1H intrabar whipsaws from front-running structural `sl_px`.
    if !has_any_4h {
        if let Some(s1) = store.bars_1h.get(idx) {
            let (closed_end_1h, period_1h) = closed_bar_count(s1, HOUR_MS, now_ms);
            if closed_end_1h > 0 {
                let pre_end_1h = if pos.opened_at_ms > 0 {
                    s1.ts_ms[..closed_end_1h]
                        .partition_point(|&ts| ts.saturating_add(period_1h) <= pos.opened_at_ms)
                } else {
                    0
                };
                let post_1h_bars = closed_end_1h.saturating_sub(pre_end_1h);
                if post_1h_bars >= 1 {
                    let latest_1h_close = s1.close[closed_end_1h - 1];
                    let pre_1h_swing = if pre_end_1h >= 2 {
                        swing_extreme(s1, pre_end_1h.saturating_sub(12), pre_end_1h, pos.side)
                    } else {
                        None
                    };
                    if let Some(swing_px) = pre_1h_swing {
                        if broke_swing(pos.side, latest_1h_close, swing_px) {
                            return Some("1h_swing_break_no_4h");
                        }
                    }
                    if post_1h_bars >= 2 && closed_end_1h >= 2 {
                        let prev_1h_close = s1.close[closed_end_1h - 2];
                        if prev_1h_close.is_finite() && latest_1h_close.is_finite() {
                            let r_prev = side_sign * (prev_1h_close - pos.entry_px) / r_unit;
                            let r_last = side_sign * (latest_1h_close - pos.entry_px) / r_unit;
                            if r_prev <= invalidation_r + BOUNDARY_EPS
                                && r_last <= invalidation_r + BOUNDARY_EPS
                            {
                                return Some("2x_1h_below_invalidation_r");
                            }
                        }
                    }
                }
            }
        }
    }

    None
}

struct SlCandidateTracker {
    side: Side,
    mark_px: f64,
    tick_sz: f64,
    best_px: Option<f64>,
    best_reason: &'static str,
}

impl SlCandidateTracker {
    fn new(side: Side, mark_px: f64, tick_sz: f64) -> Self {
        Self {
            side,
            mark_px,
            tick_sz,
            best_px: None,
            best_reason: "",
        }
    }

    fn propose(&mut self, raw_px: f64, reason: &'static str) {
        if !raw_px.is_finite() || raw_px <= 0.0 {
            return;
        }
        // Round to nearest tick, stepping 1 tick toward safety if nearest-rounding
        // nudged an otherwise valid candidate across the 2*tick_sz mark buffer.
        let mut rounded = round_to_tick(raw_px, self.tick_sz);
        if !is_safe_side_of_mark(self.side, rounded, self.mark_px, self.tick_sz)
            && is_safe_side_of_mark(self.side, raw_px, self.mark_px, self.tick_sz)
        {
            rounded = match self.side {
                Side::Long => floor_to_tick(raw_px, self.tick_sz),
                Side::Short => ceil_to_tick(raw_px, self.tick_sz),
            };
        }

        if !is_safe_side_of_mark(self.side, rounded, self.mark_px, self.tick_sz) {
            return;
        }

        let eps = 1e-9 * self.tick_sz.max(1e-8);
        let is_tighter = match self.best_px {
            None => true,
            Some(prev) => match self.side {
                Side::Long => rounded > prev + eps,
                Side::Short => rounded < prev - eps,
            },
        };
        if is_tighter {
            self.best_px = Some(rounded);
            self.best_reason = reason;
        }
    }
}

/// Emits `100%` emergency `FullClose` (`DD_20PCT_EMERGENCY_FLATTEN`) across all open positions
/// whenever `account_dd_pct >= 20.0%` (percentage points, `0..100` scale matching `AccountState.twr_dd_pct`).
pub fn evaluate_emergency_dd_exits(
    account_dd_pct: f64,
    positions: &[OpenPosition],
) -> Vec<ExitAction> {
    let max_dd_pct = MAX_DRAWDOWN_HALT_PCT * 100.0;
    if account_dd_pct.is_finite() && account_dd_pct < max_dd_pct - BOUNDARY_EPS {
        return Vec::new();
    }

    let mut actions = Vec::new();
    for pos in positions {
        if !pos.contracts.is_finite()
            || pos.contracts <= 0.0
            || !pos.entry_px.is_finite()
            || pos.entry_px <= 0.0
        {
            continue;
        }
        let mark_px = if pos.mark_px.is_finite() && pos.mark_px > 0.0 {
            pos.mark_px
        } else {
            pos.entry_px
        };
        let r_unit = if pos.initial_risk_dist_px.is_finite() {
            pos.initial_risk_dist_px.max(1e-8)
        } else {
            1e-8
        };
        let side_sign = pos.side.sign();
        let cur_r = side_sign * (mark_px - pos.entry_px) / r_unit;
        let raw_best = if pos.best_px.is_finite() {
            pos.best_px
        } else {
            0.0
        };
        let best_px = match pos.side {
            Side::Long => raw_best.max(mark_px),
            Side::Short => {
                if raw_best > 0.0 {
                    raw_best.min(mark_px)
                } else {
                    mark_px
                }
            }
        };
        let mfe_r = (side_sign * (best_px - pos.entry_px) / r_unit)
            .max(cur_r)
            .max(0.0);

        actions.push(ExitAction {
            inst_id: pos.inst_id.clone(),
            kind: ExitActionKind::FullClose,
            side: pos.side,
            target_sl_px: None,
            close_fraction: Some(1.0),
            cur_r,
            mfe_r,
            auto_executable: true,
            reason: format!(
                "DD_20PCT_EMERGENCY_FLATTEN: accountDdPct={:.2}% >= {:.2}%",
                account_dd_pct, max_dd_pct
            ),
        });
    }
    actions
}

/// Account-aware V10 exit evaluation: triggers `DD_20PCT_EMERGENCY_FLATTEN` across all open positions
/// when `twr_dd_pct >= 20.0%` or `account.dd20_flatten_paused`, otherwise runs `evaluate_exits`.
pub fn evaluate_exits_with_account(
    now_ms: i64,
    account: &AccountState,
    positions: &[OpenPosition],
    alphas: &[AlphaOutput; 24],
    store: &MarketStore,
    regime: &RegimeSummary,
    genome: &Genome,
) -> Vec<ExitAction> {
    let dd_pct = effective_account_dd_pct(account);
    let max_dd_pct = MAX_DRAWDOWN_HALT_PCT * 100.0;
    if account.dd20_flatten_paused || !dd_pct.is_finite() || dd_pct >= max_dd_pct - BOUNDARY_EPS {
        let reported_dd = if dd_pct.is_finite() {
            dd_pct.max(max_dd_pct)
        } else {
            max_dd_pct
        };
        return evaluate_emergency_dd_exits(reported_dd, positions);
    }
    evaluate_exits(now_ms, positions, alphas, store, regime, genome)
}

pub fn evaluate_exits(
    now_ms: i64,
    positions: &[OpenPosition],
    alphas: &[AlphaOutput; 24],
    store: &MarketStore,
    regime: &RegimeSummary,
    genome: &Genome,
) -> Vec<ExitAction> {
    let mut actions = Vec::new();

    // Sanitize evolvable Genome exit & trailing parameters within safe V10 invariants.
    let be_trigger_r = if genome.be_trigger_r.is_finite() && genome.be_trigger_r > 0.15 {
        genome.be_trigger_r.clamp(0.25, 1.25)
    } else {
        0.55
    };
    let pre_be_trigger_r = (0.75 * be_trigger_r).max(0.22);

    let lock1_trigger_r = if genome.lock1_trigger_r.is_finite() && genome.lock1_trigger_r > 0.20 {
        genome.lock1_trigger_r.max(be_trigger_r + 0.15).clamp(0.55, 1.45)
    } else {
        1.00_f64.max(be_trigger_r + 0.15)
    };
    let raw_lock1_keep = if genome.lock1_keep_r.is_finite() && genome.lock1_keep_r > 0.0 {
        genome.lock1_keep_r
    } else {
        0.55
    };

    let trail_atr_mult = if genome.trail_atr_mult.is_finite() && genome.trail_atr_mult >= 0.5 {
        genome.trail_atr_mult.clamp(0.5, 4.0)
    } else {
        1.65
    };

    let shield_activate_r =
        if genome.mfe_shield_activate_r.is_finite() && genome.mfe_shield_activate_r > 0.0 {
            genome.mfe_shield_activate_r.max(be_trigger_r)
        } else {
            0.85_f64.max(be_trigger_r)
        };
    let shield_keep_frac =
        if genome.mfe_shield_keep_frac.is_finite() && genome.mfe_shield_keep_frac > 0.0 {
            genome.mfe_shield_keep_frac.clamp(0.10, 0.90)
        } else {
            0.55
        };

    let invalidation_r = if genome.invalidation_r.is_finite() && genome.invalidation_r < -0.10 {
        genome.invalidation_r.clamp(-0.90, -0.18)
    } else {
        -0.45
    };

    let stall_bars_4h = if genome.stall_bars_4h > 0 {
        genome.stall_bars_4h.clamp(1, 24)
    } else {
        4
    };
    let genome_stall_hours = (stall_bars_4h as f64) * 4.0;

    for pos in positions {
        if !pos.contracts.is_finite()
            || pos.contracts <= 0.0
            || !pos.entry_px.is_finite()
            || pos.entry_px <= 0.0
        {
            continue;
        }

        let spec = find_instrument(&pos.inst_id);
        let tick_sz = spec.map(|s| s.tick_sz).unwrap_or(0.01).max(1e-8);
        let asset_group = spec.map(|s| s.group);
        let inst_idx = spec.map(|s| s.idx);

        let mark_px = if pos.mark_px.is_finite() && pos.mark_px > 0.0 {
            pos.mark_px
        } else {
            pos.entry_px
        };
        let side_sign = pos.side.sign();

        // 1. Immutable Original-R Invariant (P14) — strictly from initial_risk_dist_px
        let r_unit = if pos.initial_risk_dist_px.is_finite() {
            pos.initial_risk_dist_px.max(1e-8)
        } else {
            1e-8
        };
        let cur_r = side_sign * (mark_px - pos.entry_px) / r_unit;
        let raw_best = if pos.best_px.is_finite() {
            pos.best_px
        } else {
            0.0
        };
        let best_px = match pos.side {
            Side::Long => raw_best.max(mark_px),
            Side::Short => {
                if raw_best > 0.0 {
                    raw_best.min(mark_px)
                } else {
                    mark_px
                }
            }
        };
        let mfe_r = (side_sign * (best_px - pos.entry_px) / r_unit)
            .max(cur_r)
            .max(0.0);

        // BE+ offset (+0.08R default, floored to >= 15 bps so round-trip taker fees + slippage are covered)
        let fee_floor_r = ((pos.entry_px * MIN_BE_FEE_SLIP_PCT) / r_unit).min(be_trigger_r * 0.5);
        let be_plus_r = 0.08_f64.max(fee_floor_r);
        let lock1_keep_r = raw_lock1_keep.clamp(be_plus_r + 0.05, (lock1_trigger_r - 0.12).max(be_plus_r + 0.05));
        let lock2_trigger_r = 1.50_f64.max(lock1_trigger_r + 0.25);
        let lock2_keep_r = 1.10_f64
            .max(lock1_keep_r + 0.20)
            .min(lock2_trigger_r - 0.15);
        let lock3_trigger_r = 2.00_f64.max(lock2_trigger_r + 0.35);
        let lock3_keep_r = 1.55_f64
            .max(lock2_keep_r + 0.25)
            .min(lock3_trigger_r - 0.20);

        // 2. Priority 0 — Full-Coverage Missing-SL Repair (covers partial split-order gaps too)
        let covered_contracts = if pos.sl_covered_contracts.is_finite() {
            pos.sl_covered_contracts
        } else {
            0.0
        };
        let has_current_sl = pos.current_sl_px.is_finite() && pos.current_sl_px > 0.0;
        let needs_sl_repair = covered_contracts < pos.contracts * 0.999 || !has_current_sl;

        let baseline_sl_px = if needs_sl_repair {
            let fallback_initial_sl = (pos.entry_px - side_sign * r_unit).max(tick_sz);
            let raw_repair = if has_current_sl
                && is_safe_side_of_mark(pos.side, pos.current_sl_px, mark_px, tick_sz)
            {
                pos.current_sl_px
            } else {
                fallback_initial_sl
            };
            let repair_sl_px = match pos.side {
                Side::Long => {
                    let safe_max = (mark_px - 2.0 * tick_sz).max(tick_sz);
                    floor_to_tick(raw_repair.min(safe_max), tick_sz).max(tick_sz)
                }
                Side::Short => {
                    let safe_min = mark_px + 2.0 * tick_sz;
                    ceil_to_tick(raw_repair.max(safe_min), tick_sz)
                }
            };
            actions.push(ExitAction {
                inst_id: pos.inst_id.clone(),
                kind: ExitActionKind::RepairMissingSl,
                side: pos.side,
                target_sl_px: Some(repair_sl_px),
                close_fraction: None,
                cur_r,
                mfe_r,
                auto_executable: true,
                reason: "MISSING_SL_COVERAGE_REPAIR".to_string(),
            });
            repair_sl_px
        } else {
            pos.current_sl_px
        };

        let hold_hours = compute_hold_hours(now_ms, pos.opened_at_ms);
        let active_hold_hours = compute_active_market_hold_hours(now_ms, pos.opened_at_ms, asset_group);
        let is_us_weekend_closed = matches!(asset_group, Some(AssetGroup::UsEquity | AssetGroup::Metals))
            && regime.session_us == "WEEKEND_CLOSED";

        let alpha_opt = inst_idx.and_then(|idx| alphas.get(idx));
        let composite_forecast = alpha_opt
            .map(|a| composite_alpha_forecast(a, genome))
            .unwrap_or(0.0);
        let aligned_forecast = side_sign * composite_forecast;

        // 3a. Proactive Admit-Wrong Exit #1 — Confirmed 4H Structure Break (`ADMIT_WRONG_STRUCTURE_BREAK`)
        // Aligned with `wfo.rs` 4H structural horizon (`active_hold_hours >= 4.0h`) so 1H noise never front-runs `sl_px`.
        if !is_us_weekend_closed
            && cur_r <= invalidation_r + BOUNDARY_EPS
            && active_hold_hours >= 4.0 - BOUNDARY_EPS
        {
            if let Some(break_detail) =
                check_structural_invalidation(pos, r_unit, invalidation_r, now_ms, inst_idx, store)
            {
                actions.push(ExitAction {
                    inst_id: pos.inst_id.clone(),
                    kind: ExitActionKind::FullClose,
                    side: pos.side,
                    target_sl_px: None,
                    close_fraction: Some(1.0),
                    cur_r,
                    mfe_r,
                    auto_executable: true,
                    reason: format!(
                        "ADMIT_WRONG_STRUCTURE_BREAK: {} curR={:+.2} <= invR={:+.2}",
                        break_detail, cur_r, invalidation_r
                    ),
                });
                continue;
            }
        }

        // 3b. Proactive Admit-Wrong Exit #2 — Entry Thesis / Alpha Reversal (`ADMIT_WRONG_THESIS_INVALIDATED`)
        // Strong opposite composite alpha forecast (`side * forecast <= -7.5`) after initial noise buffer while losing or before BE.
        if !is_us_weekend_closed
            && active_hold_hours >= 2.0 - BOUNDARY_EPS
            && alpha_opt.is_some()
            && aligned_forecast <= -7.5 + BOUNDARY_EPS
            && cur_r < 0.25 - BOUNDARY_EPS
            && mfe_r < be_trigger_r - BOUNDARY_EPS
        {
            actions.push(ExitAction {
                inst_id: pos.inst_id.clone(),
                kind: ExitActionKind::FullClose,
                side: pos.side,
                target_sl_px: None,
                close_fraction: Some(1.0),
                cur_r,
                mfe_r,
                auto_executable: true,
                reason: format!(
                    "ADMIT_WRONG_THESIS_INVALIDATED: forecast={:+.2} curR={:+.2} mfeR={:+.2}",
                    composite_forecast, cur_r, mfe_r
                ),
            });
            continue;
        }

        // 3c. Proactive Admit-Wrong Exit #3 — Time-Stall Over N 4H Bars (`ADMIT_WRONG_TIME_STALL`)
        // Active market hold >= genome.stall_bars_4h * 4.0h without expected progress (`mfe_r < 0.40R && cur_r <= 0.05R`,
        // or `cur_r <= -0.15R` with fading momentum).
        if !is_us_weekend_closed && active_hold_hours >= genome_stall_hours - BOUNDARY_EPS {
            let fading_momentum = match alpha_opt {
                Some(a) => {
                    let aligned_1h = side_sign * a.chg_1h_pct;
                    let aligned_4h = side_sign * a.chg_4h_pct;
                    aligned_forecast <= 2.0 + BOUNDARY_EPS
                        || (aligned_1h <= 0.0 && aligned_4h <= 0.0)
                }
                None => true,
            };
            let stalled_flat = mfe_r < 0.40 - BOUNDARY_EPS && cur_r <= 0.05 + BOUNDARY_EPS;
            let stalled_underwater = cur_r <= -0.15 + BOUNDARY_EPS && fading_momentum;

            if stalled_flat || stalled_underwater {
                actions.push(ExitAction {
                    inst_id: pos.inst_id.clone(),
                    kind: ExitActionKind::FullClose,
                    side: pos.side,
                    target_sl_px: None,
                    close_fraction: Some(1.0),
                    cur_r,
                    mfe_r,
                    auto_executable: true,
                    reason: format!(
                        "ADMIT_WRONG_TIME_STALL: held={:.1}h (raw={:.1}h) >= {:.1}h ({}x4H) curR={:+.2} mfeR={:+.2}",
                        active_hold_hours, hold_hours, genome_stall_hours, stall_bars_4h, cur_r, mfe_r
                    ),
                });
                continue;
            }
        }

        let (real_atr_1h, eff_atr_1h) =
            resolve_atr_1h(inst_idx, alphas, store, now_ms, r_unit, genome);
        let mut sl_tracker = SlCandidateTracker::new(pos.side, mark_px, tick_sz);

        // 4a. Profit Protection on Alpha Reversal for already-profitable trades (no partial close!)
        if alpha_opt.is_some()
            && aligned_forecast <= -7.5 + BOUNDARY_EPS
            && cur_r >= 0.25 - BOUNDARY_EPS
        {
            let lock_r = be_plus_r.max(cur_r * 0.55);
            sl_tracker.propose(
                px_at_r(pos.entry_px, pos.side, r_unit, lock_r),
                "SIGNAL_REVERSAL_PROFIT_LOCK",
            );
        }

        // 4b. NYSE Pre-Close (`15:30–16:00 ET`) & Friday Pre-Weekend Protection (US Equity & Metals)
        if matches!(asset_group, Some(AssetGroup::UsEquity | AssetGroup::Metals)) {
            let is_friday_pre =
                regime.is_friday_pre_close || regime.session_us == "FRIDAY_PRE_CLOSE";
            let is_us_pre =
                regime.is_us_pre_close || is_friday_pre || regime.session_us == "PRE_CLOSE_WINDOW";

            if is_friday_pre {
                if cur_r >= 0.20 - BOUNDARY_EPS {
                    sl_tracker.propose(
                        px_at_r(pos.entry_px, pos.side, r_unit, be_plus_r),
                        "FRIDAY_PRE_CLOSE_BE_LOCK",
                    );
                    if cur_r >= 0.80 - BOUNDARY_EPS {
                        sl_tracker.propose(
                            px_at_r(pos.entry_px, pos.side, r_unit, (cur_r * 0.60).max(be_plus_r)),
                            "FRIDAY_PRE_CLOSE_PROFIT_LOCK",
                        );
                    }
                } else {
                    sl_tracker.propose(
                        mark_px - side_sign * (1.15 * eff_atr_1h),
                        "FRIDAY_PRE_CLOSE_ATR_TIGHTEN",
                    );
                }
            } else if is_us_pre {
                if cur_r >= 0.35 - BOUNDARY_EPS {
                    sl_tracker.propose(
                        px_at_r(pos.entry_px, pos.side, r_unit, be_plus_r),
                        "NYSE_PRE_CLOSE_BE_LOCK",
                    );
                    if cur_r >= 1.00 - BOUNDARY_EPS {
                        sl_tracker.propose(
                            px_at_r(pos.entry_px, pos.side, r_unit, (cur_r * 0.55).max(be_plus_r)),
                            "NYSE_PRE_CLOSE_PROFIT_LOCK",
                        );
                    }
                } else {
                    sl_tracker.propose(
                        mark_px - side_sign * (1.30 * eff_atr_1h),
                        "NYSE_PRE_CLOSE_ATR_TIGHTEN",
                    );
                }
            }
        }

        // 4c. Mildly-positive Time-Stall BE+ lock (when held >= stall window in small profit `+0.18R..be_trigger_r`)
        if !is_us_weekend_closed
            && active_hold_hours >= genome_stall_hours - BOUNDARY_EPS
            && mfe_r < be_trigger_r
            && cur_r >= (be_plus_r + 0.10).max(0.18) - BOUNDARY_EPS
        {
            sl_tracker.propose(
                px_at_r(pos.entry_px, pos.side, r_unit, be_plus_r),
                "TIME_STALL_BE_PLUS_LOCK",
            );
        }

        // 5. V10 Monotonic Full-Size Trailing Ladders (ZERO PartialClose across ALL profiles!)
        let mut emitted_full_close = false;
        let trail_atr = if real_atr_1h > 0.0 {
            real_atr_1h
        } else {
            eff_atr_1h
        };

        match pos.profile {
            ExitProfile::RunnerPure | ExitProfile::SwingHybrid => {
                // Step 0: Pre-BE risk compression
                if mfe_r >= pre_be_trigger_r - BOUNDARY_EPS {
                    sl_tracker.propose(
                        px_at_r(pos.entry_px, pos.side, r_unit, -0.25),
                        "PRE_BE_RISK_COMPRESSION",
                    );
                }
                // Step 1: BE+ fee-covered profit floor once mfe_r >= genome.be_trigger_r
                if mfe_r >= be_trigger_r - BOUNDARY_EPS {
                    sl_tracker.propose(
                        px_at_r(pos.entry_px, pos.side, r_unit, be_plus_r),
                        "BE_PLUS_FEE_LOCK",
                    );
                }
                // Step 2: First stepped profit lock (genome.lock1_trigger_r -> genome.lock1_keep_r)
                if mfe_r >= lock1_trigger_r - BOUNDARY_EPS {
                    sl_tracker.propose(
                        px_at_r(pos.entry_px, pos.side, r_unit, lock1_keep_r),
                        "PROFIT_LOCK_STEP_1",
                    );
                }
                // Step 3: +1.50R -> +1.10R stepped profit lock
                if mfe_r >= lock2_trigger_r - BOUNDARY_EPS {
                    sl_tracker.propose(
                        px_at_r(pos.entry_px, pos.side, r_unit, lock2_keep_r),
                        "PROFIT_LOCK_1_5R",
                    );
                }
                // Step 4: +2.00R -> max(+1.55R, MFE shield, bestPx - trail_atr_mult * ATR_1H)
                if mfe_r >= lock3_trigger_r - BOUNDARY_EPS {
                    sl_tracker.propose(
                        px_at_r(pos.entry_px, pos.side, r_unit, lock3_keep_r),
                        "PROFIT_LOCK_2_0R",
                    );
                    let shield_lock_r = (mfe_r * shield_keep_frac).max(lock3_keep_r);
                    sl_tracker.propose(
                        px_at_r(pos.entry_px, pos.side, r_unit, shield_lock_r),
                        "MFE_GIVEBACK_SHIELD",
                    );
                    if trail_atr > 0.0 {
                        sl_tracker.propose(
                            best_px - side_sign * (trail_atr_mult * trail_atr),
                            "CHANDELIER_ATR_TRAIL",
                        );
                    }
                } else if pos.profile == ExitProfile::SwingHybrid
                    && mfe_r >= shield_activate_r - BOUNDARY_EPS
                {
                    // SwingHybrid activates MFE shield & ATR trail earlier (`mfe_shield_activate_r`), STILL 0% partial close!
                    let shield_lock_r = (mfe_r * shield_keep_frac).max(be_plus_r);
                    sl_tracker.propose(
                        px_at_r(pos.entry_px, pos.side, r_unit, shield_lock_r),
                        "MFE_GIVEBACK_SHIELD",
                    );
                    if trail_atr > 0.0 && mfe_r >= lock1_trigger_r - BOUNDARY_EPS {
                        sl_tracker.propose(
                            best_px - side_sign * (trail_atr_mult * trail_atr),
                            "CHANDELIER_ATR_TRAIL",
                        );
                    }
                }
            }

            ExitProfile::ScalpTarget => {
                let tp_r = if genome.tp_reward_r.is_finite() && genome.tp_reward_r > 0.0 {
                    genome.tp_reward_r
                } else {
                    1.8
                };
                if cur_r >= tp_r - BOUNDARY_EPS {
                    actions.push(ExitAction {
                        inst_id: pos.inst_id.clone(),
                        kind: ExitActionKind::FullClose,
                        side: pos.side,
                        target_sl_px: None,
                        close_fraction: Some(1.0),
                        cur_r,
                        mfe_r,
                        auto_executable: true,
                        reason: "SCALP_TP_REACHED".to_string(),
                    });
                    emitted_full_close = true;
                } else {
                    if mfe_r >= pre_be_trigger_r.min(0.40) - BOUNDARY_EPS {
                        sl_tracker.propose(
                            px_at_r(pos.entry_px, pos.side, r_unit, -0.20),
                            "SCALP_PRE_BE_RISK_CUT",
                        );
                    }
                    if mfe_r >= be_trigger_r - BOUNDARY_EPS {
                        sl_tracker.propose(
                            px_at_r(pos.entry_px, pos.side, r_unit, be_plus_r),
                            "SCALP_BE_PLUS_LOCK",
                        );
                    }
                    if mfe_r >= lock1_trigger_r - BOUNDARY_EPS {
                        sl_tracker.propose(
                            px_at_r(pos.entry_px, pos.side, r_unit, lock1_keep_r),
                            "SCALP_PROFIT_LOCK_STEP_1",
                        );
                    }
                }
            }

            ExitProfile::AiCustom => {
                if mfe_r >= be_trigger_r.max(0.75) - BOUNDARY_EPS {
                    sl_tracker.propose(
                        px_at_r(pos.entry_px, pos.side, r_unit, be_plus_r),
                        "AI_CUSTOM_CATASTROPHE_BE_FLOOR",
                    );
                }
                if mfe_r >= lock2_trigger_r - BOUNDARY_EPS {
                    sl_tracker.propose(
                        px_at_r(pos.entry_px, pos.side, r_unit, lock2_keep_r),
                        "AI_CUSTOM_PROFIT_FLOOR",
                    );
                }

                let wake_above = pos
                    .custom_wake_above_px
                    .filter(|px| px.is_finite() && *px > 0.0 && mark_px >= *px - BOUNDARY_EPS);
                let wake_below = pos
                    .custom_wake_below_px
                    .filter(|px| px.is_finite() && *px > 0.0 && mark_px <= *px + BOUNDARY_EPS);

                if wake_above.is_some() || wake_below.is_some() {
                    let reason = if wake_above.is_some() {
                        "CUSTOM_WAKE_ABOVE_PX".to_string()
                    } else {
                        "CUSTOM_WAKE_BELOW_PX".to_string()
                    };
                    actions.push(ExitAction {
                        inst_id: pos.inst_id.clone(),
                        kind: ExitActionKind::WakeAiDecision,
                        side: pos.side,
                        target_sl_px: None,
                        close_fraction: None,
                        cur_r,
                        mfe_r,
                        auto_executable: false,
                        reason,
                    });
                }
            }
        }

        // 6. Strict Monotonicity & Safe-Mark Verification before emitting MoveSl
        if !emitted_full_close {
            if let Some(new_sl_px) = sl_tracker.best_px {
                let min_step = (2.0 * tick_sz).max(0.03 * r_unit);
                let step_eps = 1e-9 * mark_px.max(1.0);
                let reduces_risk_enough = if baseline_sl_px.is_finite() && baseline_sl_px > 0.0 {
                    match pos.side {
                        Side::Long => new_sl_px >= baseline_sl_px + min_step - step_eps,
                        Side::Short => new_sl_px <= baseline_sl_px - min_step + step_eps,
                    }
                } else {
                    true
                };

                if reduces_risk_enough
                    && is_safe_side_of_mark(pos.side, new_sl_px, mark_px, tick_sz)
                {
                    actions.push(ExitAction {
                        inst_id: pos.inst_id.clone(),
                        kind: ExitActionKind::MoveSl,
                        side: pos.side,
                        target_sl_px: Some(new_sl_px),
                        close_fraction: None,
                        cur_r,
                        mfe_r,
                        auto_executable: true,
                        reason: sl_tracker.best_reason.to_string(),
                    });
                }
            }
        }
    }

    // Sort strictly by ExitActionKind::priority() (REPAIR_SL -> FULL_CLOSE -> MOVE_SL -> WAKE_AI)
    actions.sort_by_key(|a| a.kind.priority());
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BarRecord, ClusterId, NUM_ACTIVE_SWAPS};

    fn empty_store() -> MarketStore {
        MarketStore {
            bars_15m: (0..NUM_ACTIVE_SWAPS).map(|_| BarSeries::default()).collect(),
            bars_1h: (0..NUM_ACTIVE_SWAPS).map(|_| BarSeries::default()).collect(),
            bars_4h: (0..NUM_ACTIVE_SWAPS).map(|_| BarSeries::default()).collect(),
        }
    }

    fn default_alphas() -> [AlphaOutput; 24] {
        std::array::from_fn(|_| AlphaOutput {
            scores: [0.0; NUM_ALPHAS],
            suggested_sl_dist_px: 2.2,
            atr_1h: 2.0,
            atr_4h: 4.0,
            er_4h: 0.5,
            rs_rank_24: 12,
            chg_1h_pct: 0.0,
            chg_4h_pct: 0.0,
            chg_24h_pct: 0.0,
            l2_imbalance: 0.0,
            rationale: String::new(),
        })
    }

    fn default_regime() -> RegimeSummary {
        RegimeSummary {
            global_regime: "TREND_EXPANSION_UP".to_string(),
            cluster_regimes: [
                (ClusterId::CryptoMajor, "TREND_EXPANSION_UP".to_string()),
                (ClusterId::CryptoEquity, "TREND_EXPANSION_UP".to_string()),
                (ClusterId::AiSemi, "TREND_EXPANSION_UP".to_string()),
                (ClusterId::MegaTech, "TREND_EXPANSION_UP".to_string()),
                (ClusterId::UsIndex, "TREND_EXPANSION_UP".to_string()),
                (ClusterId::Metals, "TREND_EXPANSION_UP".to_string()),
            ],
            session_us: "REGULAR_ACTIVE".to_string(),
            allow_us_entry: true,
            is_us_pre_close: false,
            is_friday_pre_close: false,
            breadth_up_pct: 60.0,
            breadth_down_pct: 40.0,
        }
    }

    fn sample_pos(
        inst_id: &str,
        side: Side,
        entry_px: f64,
        mark_px: f64,
        sl_px: f64,
        r_dist: f64,
    ) -> OpenPosition {
        OpenPosition {
            inst_id: inst_id.to_string(),
            side,
            contracts: 10.0,
            entry_px,
            mark_px,
            current_sl_px: sl_px,
            current_tp_px: None,
            initial_risk_dist_px: r_dist,
            best_px: mark_px,
            worst_px: entry_px,
            sl_covered_contracts: 10.0,
            sl_algo_id: "algo_1".to_string(),
            partial_harvest_done: false,
            opened_at_ms: 1_766_000_000_000,
            profile: ExitProfile::RunnerPure,
            stall_hours_limit: 16.0,
            ..OpenPosition::default()
        }
    }

    #[test]
    fn immutable_original_r_prevents_phantom_ratchets() {
        let now_ms = 1_766_000_000_000 + HOUR_MS;
        let mut pos = sample_pos("QQQ-USDT-SWAP", Side::Long, 500.0, 504.40, 500.80, 10.0);
        pos.best_px = 506.60;
        let acts = evaluate_exits(
            now_ms,
            &[pos],
            &default_alphas(),
            &empty_store(),
            &default_regime(),
            &Genome::default(),
        );
        assert!(acts.is_empty());
    }

    #[test]
    fn hard_ban_zero_partial_close_across_all_profiles_and_r_levels() {
        let now_ms = 1_766_000_000_000 + 2 * HOUR_MS;
        let mut genome = Genome::default();
        // Even if legacy JSON sets partial_harvest_frac > 0, PartialClose MUST NEVER fire.
        genome.partial_harvest_frac = 0.50;
        genome.partial_harvest_r = 0.80;

        let profiles = [
            ExitProfile::RunnerPure,
            ExitProfile::SwingHybrid,
            ExitProfile::ScalpTarget,
            ExitProfile::AiCustom,
        ];
        let r_levels = [-0.9, -0.5, 0.0, 0.45, 0.60, 0.95, 1.15, 1.60, 2.25, 3.80];

        for profile in profiles {
            for &r_mult in &r_levels {
                for side in [Side::Long, Side::Short] {
                    let entry = 100.0;
                    let r_dist = 10.0;
                    let mark = entry + side.sign() * r_mult * r_dist;
                    let init_sl = entry - side.sign() * r_dist;
                    let mut pos = sample_pos("ETH-USDT-SWAP", side, entry, mark, init_sl, r_dist);
                    pos.profile = profile;
                    pos.best_px = if r_mult > 0.0 {
                        mark
                    } else {
                        entry + side.sign() * 0.2 * r_dist
                    };
                    let acts = evaluate_exits(
                        now_ms,
                        &[pos],
                        &default_alphas(),
                        &empty_store(),
                        &default_regime(),
                        &genome,
                    );
                    for act in &acts {
                        assert_ne!(
                            act.kind,
                            ExitActionKind::PartialClose,
                            "PartialClose forbidden under V10 (got {:?} on {:?} @ {}R)",
                            act,
                            profile,
                            r_mult
                        );
                        if act.kind == ExitActionKind::FullClose {
                            assert_eq!(act.close_fraction, Some(1.0));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn monotonic_stepped_profit_lock_and_trailing_sl_respect_genome() {
        let now_ms = 1_766_000_000_000 + 2 * HOUR_MS;
        let mut genome = Genome::default();
        genome.be_trigger_r = 0.55;
        genome.lock1_trigger_r = 1.00;
        genome.lock1_keep_r = 0.55;
        genome.trail_atr_mult = 1.50;
        genome.mfe_shield_keep_frac = 0.60;

        let mut alphas = default_alphas();
        let sol_idx = find_instrument("SOL-USDT-SWAP").unwrap().idx;
        alphas[sol_idx].atr_1h = 2.0;

        // 1) At +0.60R -> BE+ (+0.08R = 100.80)
        let p_be = sample_pos("SOL-USDT-SWAP", Side::Long, 100.0, 106.0, 90.0, 10.0);
        let acts_be = evaluate_exits(now_ms, &[p_be], &alphas, &empty_store(), &default_regime(), &genome);
        assert_eq!(acts_be.len(), 1);
        assert_eq!(acts_be[0].kind, ExitActionKind::MoveSl);
        assert_eq!(acts_be[0].target_sl_px, Some(100.8));

        // 2) At +1.05R -> lock1_keep_r (+0.55R = 105.50)
        let p_l1 = sample_pos("SOL-USDT-SWAP", Side::Long, 100.0, 110.5, 100.8, 10.0);
        let acts_l1 = evaluate_exits(now_ms, &[p_l1], &alphas, &empty_store(), &default_regime(), &genome);
        assert_eq!(acts_l1.len(), 1);
        assert_eq!(acts_l1[0].target_sl_px, Some(105.5));

        // 3) At +1.55R -> +1.10R (= 111.00)
        let p_l2 = sample_pos("SOL-USDT-SWAP", Side::Long, 100.0, 115.5, 105.5, 10.0);
        let acts_l2 = evaluate_exits(now_ms, &[p_l2], &alphas, &empty_store(), &default_regime(), &genome);
        assert_eq!(acts_l2.len(), 1);
        assert_eq!(acts_l2[0].target_sl_px, Some(111.0));

        // 4) At +2.50R (mark=125, best=125): max(+1.55R=115.5, shield=0.60*2.5R=+1.50R=115.0, 125 - 1.5*2.0 = 122.0) -> 122.0!
        let p_l3 = sample_pos("SOL-USDT-SWAP", Side::Long, 100.0, 125.0, 111.0, 10.0);
        let acts_l3 = evaluate_exits(now_ms, &[p_l3], &alphas, &empty_store(), &default_regime(), &genome);
        assert_eq!(acts_l3.len(), 1);
        assert_eq!(acts_l3[0].target_sl_px, Some(122.0));

        // 5) Monotonicity: if price pulls back to 123.5 while current_sl_px is already 122.5, SL never loosens!
        let mut p_pullback = sample_pos("SOL-USDT-SWAP", Side::Long, 100.0, 123.5, 122.5, 10.0);
        p_pullback.best_px = 125.0;
        let acts_pb = evaluate_exits(now_ms, &[p_pullback], &alphas, &empty_store(), &default_regime(), &genome);
        assert!(acts_pb.is_empty());
    }

    #[test]
    fn admit_wrong_all_three_triggers_and_pre_close_protection() {
        let base_ts = 1_766_000_000_000;
        let mut store = empty_store();
        let nvda_idx = find_instrument("NVDA-USDT-SWAP").map(|s| s.idx).unwrap_or(8);
        let mut recs = Vec::new();
        for k in 0..12 {
            recs.push(BarRecord {
                ts_ms: base_ts + (k as i64) * FOUR_HOUR_MS,
                open: 100.0,
                high: 102.0,
                low: 97.0,
                close: 100.0,
                vol: 100.0,
                oi_usd: 0.0,
                funding_rate: 0.0,
            });
        }
        let entry_ts = base_ts + 12 * FOUR_HOUR_MS;
        recs.push(BarRecord {
            ts_ms: base_ts + 12 * FOUR_HOUR_MS,
            open: 100.0,
            high: 100.5,
            low: 95.0,
            close: 95.2,
            vol: 200.0,
            oi_usd: 0.0,
            funding_rate: 0.0,
        });
        store.bars_4h[nvda_idx] = BarSeries::from_records(FOUR_HOUR_MS, &recs);

        let now_ms = base_ts + 13 * FOUR_HOUR_MS + 60_000;

        // Trigger A: 1H/4H Structure Break (cur_r = -0.48R <= -0.45R + closed 4H bar broke 97.0 swing low)
        let mut p_struct = sample_pos("NVDA-USDT-SWAP", Side::Long, 100.0, 95.2, 90.0, 10.0);
        p_struct.opened_at_ms = entry_ts;

        // Trigger B: Entry Thesis / Alpha Reversal (composite forecast = -9.0 <= -7.5 while cur_r = -0.15R < 0.25R & mfe_r = 0.20R < 0.55R)
        let mut alphas = default_alphas();
        let btc_idx = find_instrument("BTC-USDT-SWAP").unwrap().idx;
        alphas[btc_idx].scores = [-10.0, -9.0, -8.5, -9.5, -8.0];
        let mut p_thesis = sample_pos("BTC-USDT-SWAP", Side::Long, 90_000.0, 89_700.0, 88_000.0, 2_000.0);
        p_thesis.opened_at_ms = now_ms - 2 * HOUR_MS;
        p_thesis.best_px = 90_400.0; // mfe_r = +0.20R < be_trigger_r (0.55R)

        // Trigger C: Time-Stall Over N=4 4H Bars (held 16.5h >= 16.0h, mfe_r = 0.25R < 0.40R, cur_r = -0.05R <= 0.05R)
        let mut p_stall = sample_pos("ETH-USDT-SWAP", Side::Short, 3_000.0, 3_005.0, 3_100.0, 100.0);
        p_stall.opened_at_ms = now_ms - (16 * HOUR_MS + 1_800_000);
        p_stall.best_px = 2_975.0; // mfe_r = +0.25R < 0.40R

        // Friday Pre-Close BE+ Protection on profitable Metals position
        let mut regime = default_regime();
        regime.is_friday_pre_close = true;
        let mut p_fri = sample_pos("XAU-USDT-SWAP", Side::Long, 100.0, 102.5, 90.0, 10.0);
        p_fri.opened_at_ms = now_ms - 2 * HOUR_MS;

        let acts = evaluate_exits(
            now_ms,
            &[p_fri, p_struct, p_thesis, p_stall],
            &alphas,
            &store,
            &regime,
            &Genome::default(),
        );
        assert_eq!(acts.len(), 4);

        let by_inst = |id: &str| acts.iter().find(|a| a.inst_id == id).unwrap();

        let a_struct = by_inst("NVDA-USDT-SWAP");
        assert_eq!(a_struct.kind, ExitActionKind::FullClose);
        assert_eq!(a_struct.close_fraction, Some(1.0));
        assert!(a_struct.reason.starts_with("ADMIT_WRONG_STRUCTURE_BREAK"));

        let a_thesis = by_inst("BTC-USDT-SWAP");
        assert_eq!(a_thesis.kind, ExitActionKind::FullClose);
        assert_eq!(a_thesis.close_fraction, Some(1.0));
        assert!(a_thesis.reason.starts_with("ADMIT_WRONG_THESIS_INVALIDATED"));

        let a_stall = by_inst("ETH-USDT-SWAP");
        assert_eq!(a_stall.kind, ExitActionKind::FullClose);
        assert_eq!(a_stall.close_fraction, Some(1.0));
        assert!(a_stall.reason.starts_with("ADMIT_WRONG_TIME_STALL"));

        let a_fri = by_inst("XAU-USDT-SWAP");
        assert_eq!(a_fri.kind, ExitActionKind::MoveSl);
        assert_eq!(a_fri.target_sl_px, Some(100.8));
    }

    #[test]
    fn causal_bar_cutoff_blocks_future_bar_leakage_and_zero_cutoff() {
        let base_ts = 1_766_000_000_000;
        let nvda_idx = find_instrument("NVDA-USDT-SWAP").unwrap().idx;

        let mut causal_recs = Vec::new();
        for k in 0..12 {
            causal_recs.push(BarRecord {
                ts_ms: base_ts + (k as i64) * FOUR_HOUR_MS,
                open: 100.0,
                high: 102.0,
                low: 97.0,
                close: 100.0,
                vol: 100.0,
                oi_usd: 0.0,
                funding_rate: 0.0,
            });
        }

        let mut store_clean = empty_store();
        store_clean.bars_4h[nvda_idx] = BarSeries::from_records(FOUR_HOUR_MS, &causal_recs);

        // Poisoned store adds a future unclosed/future 4H bar breaking swing low to 92.0!
        let mut poisoned_recs = causal_recs.clone();
        poisoned_recs.push(BarRecord {
            ts_ms: base_ts + 12 * FOUR_HOUR_MS, // closes at base_ts + 13 * 4H > now_ms!
            open: 100.0,
            high: 100.0,
            low: 91.0,
            close: 92.0,
            vol: 9999.0,
            oi_usd: 0.0,
            funding_rate: 0.0,
        });
        let mut store_poisoned = empty_store();
        store_poisoned.bars_4h[nvda_idx] = BarSeries::from_records(FOUR_HOUR_MS, &poisoned_recs);

        // now_ms is midway through bar 12 (bar 12 has NOT closed yet!)
        let entry_ts = base_ts + 12 * FOUR_HOUR_MS + 600_000;
        let now_ms = entry_ts + 2 * HOUR_MS;
        let mut pos = sample_pos("NVDA-USDT-SWAP", Side::Long, 100.0, 95.0, 90.0, 10.0);
        pos.opened_at_ms = entry_ts;

        let acts_clean = evaluate_exits(
            now_ms,
            &[pos.clone()],
            &default_alphas(),
            &store_clean,
            &default_regime(),
            &Genome::default(),
        );
        let acts_poisoned = evaluate_exits(
            now_ms,
            &[pos.clone()],
            &default_alphas(),
            &store_poisoned,
            &default_regime(),
            &Genome::default(),
        );
        assert_eq!(acts_clean.len(), acts_poisoned.len());
        assert!(acts_poisoned.is_empty(), "Unclosed future 4H bar must NOT trigger structure break");

        // Also verify cutoff_ms <= 0 sees 0 bars (fixes red-team #127 item 5)
        assert_eq!(closed_bar_count(&store_poisoned.bars_4h[nvda_idx], FOUR_HOUR_MS, 0).0, 0);
        assert_eq!(closed_bar_count(&store_poisoned.bars_4h[nvda_idx], FOUR_HOUR_MS, -1).0, 0);
    }

    #[test]
    fn emergency_20pct_dd_flattens_100pct() {
        let now_ms = 1_766_000_000_000 + HOUR_MS;
        let p1 = sample_pos("BTC-USDT-SWAP", Side::Long, 90_000.0, 91_000.0, 88_000.0, 2_000.0);
        let p2 = sample_pos("ETH-USDT-SWAP", Side::Short, 3_000.0, 2_980.0, 3_100.0, 100.0);

        assert!(evaluate_emergency_dd_exits(19.5, &[p1.clone(), p2.clone()]).is_empty());

        let mut acct = AccountState::default();
        acct.twr_dd_pct = 20.0;
        let acts = evaluate_exits_with_account(
            now_ms,
            &acct,
            &[p1, p2],
            &default_alphas(),
            &empty_store(),
            &default_regime(),
            &Genome::default(),
        );
        assert_eq!(acts.len(), 2);
        for act in &acts {
            assert_eq!(act.kind, ExitActionKind::FullClose);
            assert_eq!(act.close_fraction, Some(1.0));
            assert!(act.reason.starts_with("DD_20PCT_EMERGENCY_FLATTEN"));
        }
    }

    #[test]
    fn short_side_symmetry_ratchets_admit_wrong_and_split_sl_gap_repair() {
        let now_ms = 1_766_000_000_000 + 3 * HOUR_MS;
        let genome = Genome::default();
        let mut alphas = default_alphas();
        let eth_idx = find_instrument("ETH-USDT-SWAP").unwrap().idx;
        alphas[eth_idx].atr_1h = 15.0;

        // 1) Short ETH @ 3000, r_dist=100, mark=2780 (+2.20R): SL ratchets DOWN monotonically, 0 PartialClose
        let p_short_win = sample_pos("ETH-USDT-SWAP", Side::Short, 3000.0, 2780.0, 3100.0, 100.0);
        let acts_win = evaluate_exits(
            now_ms,
            &[p_short_win],
            &alphas,
            &empty_store(),
            &default_regime(),
            &genome,
        );
        assert_eq!(acts_win.len(), 1);
        assert_eq!(acts_win[0].kind, ExitActionKind::MoveSl);
        let sl_target = acts_win[0].target_sl_px.unwrap();
        // +2.2R on short locks at least +1.55R (2845) or Chandelier (2780 + 1.65*15 = 2804.75) -> tightest is 2804.75
        assert!(
            (sl_target - 2804.75).abs() < 0.02,
            "expected short Chandelier SL ~2804.75, got {}",
            sl_target
        );

        // 2) Short thesis flip: bullish composite forecast +8.5 against Short while cur_r = -0.20R -> ADMIT_WRONG_THESIS_INVALIDATED
        alphas[eth_idx].scores = [9.0, 8.5, 8.0, 9.0, 8.0];
        let mut p_short_flip = sample_pos("ETH-USDT-SWAP", Side::Short, 3000.0, 3020.0, 3100.0, 100.0);
        p_short_flip.best_px = 2980.0; // mfe_r = +0.20R < be_trigger_r
        let acts_flip = evaluate_exits(
            now_ms,
            &[p_short_flip],
            &alphas,
            &empty_store(),
            &default_regime(),
            &genome,
        );
        assert_eq!(acts_flip.len(), 1);
        assert_eq!(acts_flip[0].kind, ExitActionKind::FullClose);
        assert_eq!(acts_flip[0].close_fraction, Some(1.0));
        assert!(acts_flip[0].reason.starts_with("ADMIT_WRONG_THESIS_INVALIDATED"));

        // 3) Split-order partial SL coverage gap (2.20 covered < 3.00 total contracts) immediately triggers RepairMissingSl
        alphas[eth_idx].scores = [0.0; NUM_ALPHAS];
        let mut p_gap = sample_pos("ETH-USDT-SWAP", Side::Long, 3000.0, 3010.0, 2900.0, 100.0);
        p_gap.contracts = 3.00;
        p_gap.sl_covered_contracts = 2.20;
        let acts_gap = evaluate_exits(
            now_ms,
            &[p_gap],
            &alphas,
            &empty_store(),
            &default_regime(),
            &genome,
        );
        assert_eq!(acts_gap[0].kind, ExitActionKind::RepairMissingSl);
        assert_eq!(acts_gap[0].target_sl_px, Some(2900.0));
    }

    #[test]
    fn pre_entry_4h_bars_1h_noise_and_weekend_stall_do_not_prematurely_kill_trades() {
        let base_ts = 1_766_000_000_000;
        let eth_idx = find_instrument("ETH-USDT-SWAP").unwrap().idx;
        let mut store = empty_store();

        // Build 12 pre-entry 4H bars where bar 11 consolidated at 94.0 (below breakout entry 100.0 - 0.45R = 95.5)
        // with pre-entry 12-bar 4H structural swing low at 92.0.
        let mut recs_4h = Vec::new();
        for k in 0..12 {
            let close = if k == 11 { 94.0 } else { 96.0 };
            recs_4h.push(BarRecord {
                ts_ms: base_ts + (k as i64) * FOUR_HOUR_MS,
                open: 96.0,
                high: 100.2,
                low: 92.0,
                close,
                vol: 100.0,
                oi_usd: 0.0,
                funding_rate: 0.0,
            });
        }
        // First post-entry 4H bar (k=12) pulls back to 95.2 (-0.48R <= -0.45R), STILL ABOVE 4H swing low 92.0!
        let entry_ts = base_ts + 12 * FOUR_HOUR_MS;
        recs_4h.push(BarRecord {
            ts_ms: base_ts + 12 * FOUR_HOUR_MS,
            open: 100.0,
            high: 100.5,
            low: 94.5,
            close: 95.2,
            vol: 120.0,
            oi_usd: 0.0,
            funding_rate: 0.0,
        });
        store.bars_4h[eth_idx] = BarSeries::from_records(FOUR_HOUR_MS, &recs_4h);

        // Also populate 1H bars breaking a local 1H swing low (97.5) while 4H structure (92.0) holds!
        let mut recs_1h = Vec::new();
        for h in 0..52 {
            let is_post = (h as i64) * HOUR_MS >= 12 * FOUR_HOUR_MS;
            recs_1h.push(BarRecord {
                ts_ms: base_ts + (h as i64) * HOUR_MS,
                open: if is_post { 96.0 } else { 98.5 },
                high: if is_post { 96.5 } else { 100.0 },
                low: if is_post { 94.8 } else { 97.5 },
                close: if is_post { 95.2 } else { 99.0 },
                vol: 50.0,
                oi_usd: 0.0,
                funding_rate: 0.0,
            });
        }
        store.bars_1h[eth_idx] = BarSeries::from_records(HOUR_MS, &recs_1h);

        let mut pos = sample_pos("ETH-USDT-SWAP", Side::Long, 100.0, 95.2, 90.0, 10.0);
        pos.opened_at_ms = entry_ts;

        // After 1 post-entry 4H bar (`post_4h_bars == 1`), neither pre-entry bar k=11 nor 1H local swing noise
        // may prematurely trigger ADMIT_WRONG_STRUCTURE_BREAK!
        let now_after_1_bar = base_ts + 13 * FOUR_HOUR_MS + 60_000;
        let acts_1 = evaluate_exits(
            now_after_1_bar,
            &[pos.clone()],
            &default_alphas(),
            &store,
            &default_regime(),
            &Genome::default(),
        );
        assert!(
            acts_1.is_empty(),
            "1 post-entry 4H bar + pre-entry bar + 1H local swing break must NOT prematurely exit: {:?}",
            acts_1
        );

        // Once a 2nd consecutive post-entry 4H bar (k=13) ALSO closes <= -0.45R (`post_4h_bars == 2`),
        // `2x_4h_below_invalidation_r` confirms genuine invalidation and fires ADMIT_WRONG_STRUCTURE_BREAK.
        recs_4h.push(BarRecord {
            ts_ms: base_ts + 13 * FOUR_HOUR_MS,
            open: 95.2,
            high: 95.8,
            low: 94.6,
            close: 95.1,
            vol: 130.0,
            oi_usd: 0.0,
            funding_rate: 0.0,
        });
        store.bars_4h[eth_idx] = BarSeries::from_records(FOUR_HOUR_MS, &recs_4h);
        let now_after_2_bars = base_ts + 14 * FOUR_HOUR_MS + 60_000;
        let acts_2 = evaluate_exits(
            now_after_2_bars,
            &[pos],
            &default_alphas(),
            &store,
            &default_regime(),
            &Genome::default(),
        );
        assert_eq!(acts_2.len(), 1);
        assert_eq!(acts_2[0].kind, ExitActionKind::FullClose);
        assert!(acts_2[0].reason.contains("2x_4h_below_invalidation_r"));

        // Weekend guard: NVDA opened Friday 20:00 UTC (2026-12-18T20:00:00Z = 1797624000000)
        // evaluated Sunday 20:00 UTC (48h wall-clock, only 4h active market time) must NOT stall-close.
        let fri_20_utc = 1_797_624_000_000_i64;
        let sun_20_utc = fri_20_utc + 48 * HOUR_MS;
        let active_h = compute_active_market_hold_hours(
            sun_20_utc,
            fri_20_utc,
            Some(AssetGroup::UsEquity),
        );
        assert!(
            (active_h - 4.0).abs() < 0.05,
            "expected ~4.0 active market hours before weekend close, got {}",
            active_h
        );
        let mut nvda_pos = sample_pos("NVDA-USDT-SWAP", Side::Long, 100.0, 99.8, 90.0, 10.0);
        nvda_pos.opened_at_ms = fri_20_utc;
        let mut wknd_regime = default_regime();
        wknd_regime.session_us = "WEEKEND_CLOSED".to_string();
        let acts_wknd = evaluate_exits(
            sun_20_utc,
            &[nvda_pos],
            &default_alphas(),
            &empty_store(),
            &wknd_regime,
            &Genome::default(),
        );
        assert!(acts_wknd.is_empty(), "Weekend-closed US equity must not trigger time-stall");
    }
}
