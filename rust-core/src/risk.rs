// free signals: https://194-242-56-10.sslip.io/m/gh
//! V10 Dual-Layer Pre-Trade Risk Engine, Fixed 4-Step Position Sizing Solver,
//! Portfolio Slot/Margin/Beta/MaxDD-Headroom Accounting, and Graded Drawdown Circuit Breakers.

use crate::types::{
    find_instrument, AccountState, AssetGroup, InstrumentSpec, LiveQuote, OpenPosition, Side,
    SizingPlan, ACTIVE_SWAPS, DD_PRE_BRAKE_PCT, DD_TIER1_PCT, DD_TIER2_APLUS_ONLY_PCT,
    DD_TIER3_CLOSE_ONLY_PCT, DEFAULT_MMR_PROXY, MAX_CRYPTO_BETA_SAME_SIDE_PCT, MAX_CRYPTO_SLOTS,
    MAX_DRAWDOWN_HALT_PCT, MAX_METALS_SLOTS, MAX_NEW_ORDER_SLIPPAGE_BPS, MAX_NEW_ORDER_SPREAD_BPS,
    MAX_SINGLE_MARGIN_LOSS_PCT, MAX_STANDARD_LEVERAGE, MAX_TOTAL_MARGIN_PCT,
    MAX_TOTAL_OPEN_RISK_PCT, MAX_TOTAL_SLOTS, MAX_US_EQUITY_SLOTS, MIN_LIQ_SAFETY_RATIO,
    PERP_APLUS_CAP_PCT, PERP_DEFAULT_RISK_PCT, PERP_ROUTINE_CAP_PCT,
};

/// OKX Lv1 SWAP taker fee per side (`0.05%` per side, `0.10%` round-trip).
pub const SWAP_TAKER_FEE_PER_SIDE: f64 = 0.0005;

/// Conservative adverse stop-loss fill slippage buffer (`5 bps` = `0.05%`), ensuring realized SL loss
/// (including `10 bps` round-trip taker fee + entry/stop slippage) never breaches equity or `20%` margin caps.
pub const STOP_SLIPPAGE_BUFFER_RATE: f64 = 0.0005;

/// Soft expectation lower margin notice (`$55`); never inflates risk or rejects valid trades.
pub const MIN_TARGET_MARGIN_WARN_USD: f64 = 55.0;

/// Spendable USDT margin buffer (`95%` of `avail_usdt_usd`) reserving `5%` for fee/mark jitter.
pub const AVAIL_MARGIN_UTILIZATION_CAP: f64 = 0.95;

/// Maximum combined `current_dd + simultaneous_stop_loss` ceiling (`19.6%`) guarding the `20.0%` MaxDD redline.
pub const MAX_DD_HEADROOM_CEIL_PCT: f64 = 0.196;

/// Single-trade equity risk ceiling when `twr_dd_pct >= 8.0%` (`<= 2.0%`, even for A+).
pub const DD_TIER1_RISK_CAP_PCT: f64 = 0.020;

/// Single-trade equity risk ceiling when `12.0% <= twr_dd_pct < 15.0%` (`0.5x` of `2.0%` = `1.0%`, A+ only).
pub const DD_TIER2_RISK_CAP_PCT: f64 = 0.010;

/// Maximum isolated leverage allowed when `twr_dd_pct >= 8.0%` (`<= 3x`).
pub const DD_TIER1_MAX_LEVERAGE: u32 = 3;

#[derive(Debug, Clone, Copy, Default)]
pub struct PortfolioRiskSnapshot {
    pub open_risk_usd: f64,
    pub open_risk_pct: f64,
    pub mark_to_sl_risk_usd: f64,
    pub mark_to_sl_risk_pct: f64,
    pub used_margin_usd: f64,
    pub used_margin_pct: f64,
    pub crypto_beta_long_pct: f64,
    pub crypto_beta_short_pct: f64,
    pub total_slots: usize,
    pub crypto_slots: usize,
    pub us_equity_slots: usize,
    pub metals_slots: usize,
    pub dd_risk_mult: f64, // 1.0 normal (<12% DD), 0.5 at 12..15% DD (A+ only), 0.0 at >=15% DD or 36h 2-SL pause
}

#[inline]
fn step_scale(step: f64) -> (f64, f64) {
    if !step.is_finite() || step <= 0.0 {
        return (1.0, 1.0);
    }
    for d in 0..=10i32 {
        let scale = 10_f64.powi(d);
        let scaled = step * scale;
        let rounded = scaled.round();
        if rounded > 0.0 && (scaled - rounded).abs() <= 1e-7 {
            return (scale, rounded);
        }
    }
    (1e8, (step * 1e8).max(1.0))
}

/// Rounds `val` strictly downward to an exact multiple of `step`, avoiding IEEE-754 decimal drift.
#[inline]
pub fn floor_to_step(val: f64, step: f64) -> f64 {
    if !val.is_finite() || val <= 0.0 || !step.is_finite() || step <= 0.0 {
        return 0.0;
    }
    let (scale, step_int) = step_scale(step);
    let q = (val * scale) / step_int;
    let near = q.round();
    let units = if near >= 0.0 && (q - near).abs() <= 1e-10 {
        near
    } else {
        q.floor()
    };
    if units <= 0.0 {
        0.0
    } else {
        (units * step_int) / scale
    }
}

/// Rounds `val` strictly upward to an exact multiple of `step`, avoiding IEEE-754 decimal drift.
#[inline]
pub fn ceil_to_step(val: f64, step: f64) -> f64 {
    if !val.is_finite() || val <= 0.0 || !step.is_finite() || step <= 0.0 {
        return 0.0;
    }
    let (scale, step_int) = step_scale(step);
    let q = (val * scale) / step_int;
    let near = q.round();
    let units = if near >= 0.0 && (q - near).abs() <= 1e-10 {
        near
    } else {
        q.ceil()
    };
    (units * step_int) / scale
}

/// Rounds `px` to the nearest multiple of `tick_sz` with clean IEEE-754 decimal division.
#[inline]
pub fn round_tick_nearest(px: f64, tick_sz: f64) -> f64 {
    if !px.is_finite() || px <= 0.0 || !tick_sz.is_finite() || tick_sz <= 0.0 {
        return 0.0;
    }
    let (scale, step_int) = step_scale(tick_sz);
    let units = ((px * scale) / step_int).round();
    (units * step_int) / scale
}

#[inline]
fn is_crypto_beta_symbol(inst_id: &str) -> bool {
    if let Some(spec) = find_instrument(inst_id) {
        return spec.is_crypto_beta;
    }
    let s = inst_id.trim();
    s.starts_with("BTC-")
        || s.starts_with("ETH-")
        || s.starts_with("SOL-")
        || s.starts_with("DOGE-")
        || s.starts_with("MSTR-")
        || s.starts_with("COIN-")
}

#[inline]
pub fn effective_twr_dd_pct(account: &AccountState) -> f64 {
    if !account.twr_dd_pct.is_finite()
        || !account.unit_nav.is_finite()
        || !account.peak_unit_nav.is_finite()
        || account.twr_dd_pct < 0.0
        || account.unit_nav < 0.0
        || account.peak_unit_nav < 0.0
    {
        return f64::INFINITY;
    }
    let nav_dd = if account.peak_unit_nav > 0.0 {
        if account.unit_nav <= 0.0 {
            100.0
        } else if account.peak_unit_nav > account.unit_nav {
            ((account.peak_unit_nav - account.unit_nav) / account.peak_unit_nav) * 100.0
        } else {
            0.0
        }
    } else {
        0.0
    };
    account.twr_dd_pct.max(nav_dd)
}

#[inline]
fn compute_dd_multiplier(account: &AccountState) -> f64 {
    let dd_pct = effective_twr_dd_pct(account);
    if dd_pct >= MAX_DRAWDOWN_HALT_PCT * 100.0
        || account.dd20_flatten_paused
        || dd_pct >= DD_TIER3_CLOSE_ONLY_PCT * 100.0
        || account.consecutive_sl_36h >= 2
        || account.sl_streak_paused
    {
        0.0
    } else if dd_pct >= DD_TIER2_APLUS_ONLY_PCT * 100.0
        || dd_pct >= DD_PRE_BRAKE_PCT * 100.0
        || account.recent_losses_36h >= 2
    {
        0.5
    } else {
        1.0
    }
}

/// Computes isolated linear-swap approximate liquidation price and `liq_safety_ratio = liq_dist / sl_dist`
/// using `DEFAULT_MMR_PROXY` (`0.006`).
#[inline]
pub fn evaluate_liq_safety(entry_px: f64, sl_dist_px: f64, side: Side, leverage: u32) -> (f64, f64) {
    if entry_px <= 0.0 || sl_dist_px <= 0.0 || leverage < 1 {
        return (0.0, 0.0);
    }
    let lev = leverage as f64;
    let mmr = DEFAULT_MMR_PROXY;
    let cushion = (1.0 - lev * mmr).max(0.0);
    // On shorts, maintenance margin expands as price rises toward liquidation.
    let divisor = match side {
        Side::Long => lev,
        Side::Short => lev * (1.0 + mmr),
    };
    let liq_dist_pct = cushion / divisor;
    let liq_dist_px = entry_px * liq_dist_pct;
    let liq_px = match side {
        Side::Long => (entry_px - liq_dist_px).max(0.0),
        Side::Short => entry_px + liq_dist_px,
    };
    let ratio = liq_dist_px / sl_dist_px;
    (liq_px, ratio)
}

/// Checks whether integer leverage `leverage` satisfies BOTH nominal `stop_dist_pct * leverage <= 0.20`
/// AND fee+slippage-inclusive `eff_loss_pct * leverage <= MAX_SINGLE_MARGIN_LOSS_PCT` (`0.20`)
/// with zero positive tolerance. Returns `(stop_dist_pct, eff_margin_loss_pct, within_cap)`.
#[inline]
fn margin_loss_within_cap(
    rounded_limit_px: f64,
    rounded_sl_px: f64,
    sl_dist_px: f64,
    tick_sz: f64,
    leverage: u32,
) -> (f64, f64, bool) {
    if rounded_limit_px <= 0.0 || rounded_sl_px <= 0.0 || sl_dist_px <= 0.0 || leverage == 0 {
        return (0.0, 0.0, false);
    }
    let (scale, step_int) = step_scale(tick_sz);
    let limit_ticks = ((rounded_limit_px * scale) / step_int).round();
    let dist_ticks = ((sl_dist_px * scale) / step_int).round();

    let (clean_stop_dist_pct, nominal_ok) =
        if limit_ticks > 0.0 && dist_ticks > 0.0 && limit_ticks < 1e15 && dist_ticks < 1e15 {
            let lt = limit_ticks as i128;
            let dt = dist_ticks as i128;
            let lev = leverage as i128;
            let sd_pct = (dist_ticks * step_int) / (limit_ticks * step_int);
            let nom_ok = if (MAX_SINGLE_MARGIN_LOSS_PCT - 0.20).abs() < 1e-12 {
                dt * lev * 5 <= lt
            } else {
                sd_pct * (leverage as f64) <= MAX_SINGLE_MARGIN_LOSS_PCT
            };
            (sd_pct, nom_ok)
        } else {
            let sd_pct = sl_dist_px / rounded_limit_px;
            (
                sd_pct,
                sd_pct * (leverage as f64) <= MAX_SINGLE_MARGIN_LOSS_PCT,
            )
        };

    let eff_unit_loss_px = sl_dist_px
        + SWAP_TAKER_FEE_PER_SIDE * (rounded_limit_px + rounded_sl_px)
        + STOP_SLIPPAGE_BUFFER_RATE * rounded_sl_px;
    let eff_margin_loss_pct = (eff_unit_loss_px / rounded_limit_px) * (leverage as f64);
    let eff_ok = eff_margin_loss_pct <= MAX_SINGLE_MARGIN_LOSS_PCT;

    (clean_stop_dist_pct, eff_margin_loss_pct, nominal_ok && eff_ok)
}

/// Computes live portfolio slots (`P09`: strictly open exchange positions + unique in-flight open orders),
/// open risk USD/pct (zeroing ONLY positions with 100% SL coverage at or better than breakeven + fees + slippage),
/// mark-to-SL equity giveback exposure (for the `20%` MaxDD headroom guard), total isolated margin usage,
/// directional crypto-beta exposure, and graded TWR drawdown risk multiplier.
pub fn compute_portfolio_risk(
    account: &AccountState,
    positions: &[OpenPosition],
) -> PortfolioRiskSnapshot {
    let dd_risk_mult = compute_dd_multiplier(account);
    let mut total_slots = 0usize;
    let mut crypto_slots = 0usize;
    let mut us_equity_slots = 0usize;
    let mut metals_slots = 0usize;
    let mut open_risk_usd = 0.0_f64;
    let mut mark_to_sl_risk_usd = 0.0_f64;
    let mut positions_margin_usd = 0.0_f64;
    let mut crypto_beta_long_usd = 0.0_f64;
    let mut crypto_beta_short_usd = 0.0_f64;
    let mut seen_known = [false; 24];
    let mut seen_unknown: Vec<&str> = Vec::new();

    for pos in positions {
        if !pos.contracts.is_finite() {
            open_risk_usd = f64::INFINITY;
            mark_to_sl_risk_usd = f64::INFINITY;
            continue;
        }
        if pos.contracts <= 0.0 {
            continue;
        }
        let trimmed = pos.inst_id.trim();
        let spec_opt = find_instrument(trimmed);
        if let Some(spec) = spec_opt {
            if !seen_known[spec.idx] {
                seen_known[spec.idx] = true;
                total_slots += 1;
                match spec.group {
                    AssetGroup::Crypto => crypto_slots += 1,
                    AssetGroup::UsEquity => us_equity_slots += 1,
                    AssetGroup::Metals => metals_slots += 1,
                }
            }
        } else if !trimmed.is_empty() && !seen_unknown.contains(&trimmed) {
            seen_unknown.push(trimmed);
            total_slots += 1;
        }

        let ct_val = spec_opt.map(|s| s.ct_val).unwrap_or(1.0);
        let entry_px = if pos.entry_px.is_finite() && pos.entry_px > 0.0 {
            pos.entry_px
        } else if pos.mark_px.is_finite() && pos.mark_px > 0.0 {
            pos.mark_px
        } else {
            0.0
        };
        let mark_px = if pos.mark_px.is_finite() && pos.mark_px > 0.0 {
            pos.mark_px
        } else {
            entry_px
        };

        // Isolated margin accounting: max(pos.margin_usd, notional / eff_lev).
        // When pos.leverage == 0 (omitted), infer upper-bound compliant leverage from stop distance
        // so wide-stop positions (e.g. 8% -> 2x) never undercount used margin as 5x!
        let entry_notional = entry_px * pos.contracts * ct_val;
        let eff_lev = if pos.leverage >= 1 && pos.leverage <= MAX_STANDARD_LEVERAGE {
            pos.leverage as f64
        } else if pos.leverage > MAX_STANDARD_LEVERAGE {
            MAX_STANDARD_LEVERAGE as f64
        } else {
            let known_stop_dist_px =
                if pos.initial_risk_dist_px.is_finite() && pos.initial_risk_dist_px > 0.0 {
                    pos.initial_risk_dist_px
                } else if pos.current_sl_px.is_finite()
                    && pos.current_sl_px > 0.0
                    && entry_px > 0.0
                    && pos.side.sign() * (entry_px - pos.current_sl_px) > 0.0
                {
                    (entry_px - pos.current_sl_px).abs()
                } else {
                    0.0
                };
            if entry_px > 0.0 && known_stop_dist_px > 0.0 {
                let sd_pct = known_stop_dist_px / entry_px;
                let max_by_mgn = if sd_pct > 0.0 {
                    ((MAX_SINGLE_MARGIN_LOSS_PCT / sd_pct).floor() as u32)
                        .clamp(1, MAX_STANDARD_LEVERAGE)
                } else {
                    MAX_STANDARD_LEVERAGE
                };
                let mut inferred = 1u32;
                for lv in (1..=max_by_mgn).rev() {
                    let (_, ratio) = evaluate_liq_safety(entry_px, known_stop_dist_px, pos.side, lv);
                    if ratio.is_finite() && ratio >= MIN_LIQ_SAFETY_RATIO {
                        inferred = lv;
                        break;
                    }
                }
                inferred as f64
            } else {
                MAX_STANDARD_LEVERAGE as f64
            }
        };
        let calc_margin = if eff_lev > 0.0 {
            entry_notional / eff_lev
        } else {
            entry_notional
        };
        let pos_margin = if pos.margin_usd.is_finite() && pos.margin_usd > 0.0 {
            pos.margin_usd.max(calc_margin)
        } else {
            calc_margin
        };
        positions_margin_usd += pos_margin;

        let sl_valid = pos.current_sl_px.is_finite() && pos.current_sl_px > 0.0;
        let full_cov = pos.sl_covered_contracts.is_finite()
            && (pos.sl_covered_contracts + 1e-6 >= pos.contracts);

        // Breakeven + round-trip taker fees + stop slippage buffer per underlying unit
        let unit_be_buffer_px = if sl_valid {
            SWAP_TAKER_FEE_PER_SIDE * (entry_px + pos.current_sl_px)
                + STOP_SLIPPAGE_BUFFER_RATE * pos.current_sl_px
        } else {
            SWAP_TAKER_FEE_PER_SIDE * entry_px
        };
        let signed_sl_vs_entry = if sl_valid {
            pos.side.sign() * (pos.current_sl_px - entry_px)
        } else {
            -entry_px
        };
        let is_be_locked = sl_valid && full_cov && (signed_sl_vs_entry >= unit_be_buffer_px);

        let pos_risk_usd = if is_be_locked {
            0.0
        } else if sl_valid {
            let cov = if full_cov {
                pos.contracts
            } else if pos.sl_covered_contracts.is_finite() {
                pos.sl_covered_contracts.clamp(0.0, pos.contracts)
            } else {
                0.0
            };
            let uncov = (pos.contracts - cov).max(0.0);
            let cov_unit_loss_px = (-signed_sl_vs_entry + unit_be_buffer_px).max(0.0);
            let cov_risk = cov_unit_loss_px * cov * ct_val;
            // Any uncovered contracts lack exchange SL protection -> reserve full notional + fee
            let uncov_risk = if uncov > 0.0 {
                (entry_px + SWAP_TAKER_FEE_PER_SIDE * entry_px) * uncov * ct_val
            } else {
                0.0
            };
            cov_risk + uncov_risk
        } else {
            // Missing SL (`current_sl_px <= 0.0`): reserve 100% of position notional + exit fee.
            let taker_fee_est = SWAP_TAKER_FEE_PER_SIDE * entry_px * pos.contracts * ct_val;
            entry_px * pos.contracts * ct_val + taker_fee_est
        };

        // Mark-to-SL equity drop from current `total_eq_usd` (captures unrealized gain giveback on simultaneous stop-out)
        let pos_mark_to_sl_usd = if sl_valid && full_cov {
            let mark_drop_px = (pos.side.sign() * (mark_px - pos.current_sl_px)).max(0.0);
            let exit_cost_px =
                (SWAP_TAKER_FEE_PER_SIDE + STOP_SLIPPAGE_BUFFER_RATE) * pos.current_sl_px;
            (mark_drop_px + exit_cost_px) * pos.contracts * ct_val
        } else if sl_valid {
            let cov = if pos.sl_covered_contracts.is_finite() {
                pos.sl_covered_contracts.clamp(0.0, pos.contracts)
            } else {
                0.0
            };
            let uncov = (pos.contracts - cov).max(0.0);
            let mark_drop_px = (pos.side.sign() * (mark_px - pos.current_sl_px)).max(0.0);
            let exit_cost_px =
                (SWAP_TAKER_FEE_PER_SIDE + STOP_SLIPPAGE_BUFFER_RATE) * pos.current_sl_px;
            (mark_drop_px + exit_cost_px) * cov * ct_val
                + (mark_px * (1.0 + SWAP_TAKER_FEE_PER_SIDE)) * uncov * ct_val
        } else {
            mark_px * (1.0 + SWAP_TAKER_FEE_PER_SIDE) * pos.contracts * ct_val
        };

        open_risk_usd += pos_risk_usd;
        mark_to_sl_risk_usd += pos_mark_to_sl_usd;

        let is_cb = spec_opt
            .map(|s| s.is_crypto_beta)
            .unwrap_or_else(|| is_crypto_beta_symbol(trimmed));
        if is_cb {
            match pos.side {
                Side::Long => crypto_beta_long_usd += pos_risk_usd,
                Side::Short => crypto_beta_short_usd += pos_risk_usd,
            }
        }
    }

    for sym in &account.in_flight_open_symbols {
        let trimmed = sym.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(spec) = find_instrument(trimmed) {
            if !seen_known[spec.idx] {
                seen_known[spec.idx] = true;
                total_slots += 1;
                match spec.group {
                    AssetGroup::Crypto => crypto_slots += 1,
                    AssetGroup::UsEquity => us_equity_slots += 1,
                    AssetGroup::Metals => metals_slots += 1,
                }
            }
        } else if !seen_unknown.contains(&trimmed) {
            seen_unknown.push(trimmed);
            total_slots += 1;
        }
    }

    let acct_used_margin = if account.used_margin_usd.is_finite() && account.used_margin_usd > 0.0 {
        account.used_margin_usd
    } else {
        0.0
    };
    let used_margin_usd = positions_margin_usd.max(acct_used_margin);

    let (
        open_risk_pct,
        mark_to_sl_risk_pct,
        used_margin_pct,
        crypto_beta_long_pct,
        crypto_beta_short_pct,
    ) = if account.total_eq_usd.is_finite() && account.total_eq_usd > 0.0 {
        (
            open_risk_usd / account.total_eq_usd,
            mark_to_sl_risk_usd / account.total_eq_usd,
            used_margin_usd / account.total_eq_usd,
            crypto_beta_long_usd / account.total_eq_usd,
            crypto_beta_short_usd / account.total_eq_usd,
        )
    } else {
        (
            if open_risk_usd > 0.0 { 1.0 } else { 0.0 },
            if mark_to_sl_risk_usd > 0.0 { 1.0 } else { 0.0 },
            if used_margin_usd > 0.0 { 1.0 } else { 0.0 },
            if crypto_beta_long_usd > 0.0 { 1.0 } else { 0.0 },
            if crypto_beta_short_usd > 0.0 { 1.0 } else { 0.0 },
        )
    };

    PortfolioRiskSnapshot {
        open_risk_usd,
        open_risk_pct,
        mark_to_sl_risk_usd,
        mark_to_sl_risk_pct,
        used_margin_usd,
        used_margin_pct,
        crypto_beta_long_pct,
        crypto_beta_short_pct,
        total_slots,
        crypto_slots,
        us_equity_slots,
        metals_slots,
        dd_risk_mult,
    }
}

#[allow(clippy::too_many_arguments)]
fn blocked_plan(
    code: &str,
    reason: String,
    limit_px: f64,
    sl_px: f64,
    tp_px: Option<f64>,
    spread_bps: f64,
    slippage_bps: f64,
    leverage: u32,
    liq_px: f64,
    liq_safety_ratio: f64,
    stop_dist_pct: f64,
    margin_loss_pct: f64,
) -> SizingPlan {
    SizingPlan {
        allowed: false,
        block_code: code.to_string(),
        block_reason: reason,
        contracts: 0.0,
        leverage,
        limit_px,
        sl_px,
        tp_px,
        notional_usd: 0.0,
        margin_usd: 0.0,
        risk_usd: 0.0,
        risk_pct: 0.0,
        liq_px,
        liq_safety_ratio,
        spread_bps,
        slippage_bps,
        wide_stop_warning: false,
        stop_dist_pct,
        margin_loss_pct,
    }
}

/// Solves discrete isolated perpetual sizing enforcing V10 Section 2.1 Dual-Layer Constraints,
/// Section 2.2 Fixed 4-Step Position Sizing Order, and Section 2.3 Graded Drawdown & Circuit Breakers.
#[allow(clippy::too_many_arguments)]
pub fn solve_entry_sizing(
    spec: &InstrumentSpec,
    side: Side,
    quote: &LiveQuote,
    desired_limit_px: Option<f64>,
    sl_px: f64,
    tp_px: Option<f64>,
    target_margin_usd: f64, // Soft expectation hint in V10 ($55-$120+ soft warning only; never caps or inflates Step 2 risk sizing)
    risk_pct_cap: f64,      // Requested single-trade equity risk fraction (default 2.0%, routine <= 3.0%, A+ <= 4.5%)
    is_aplus: bool,
    max_lever_req: u32,
    account: &AccountState,
    positions: &[OpenPosition],
    portfolio_risk: &PortfolioRiskSnapshot,
) -> SizingPlan {
    // 1. Outermost Governance & Emergency Halts
    if account.kill_switch {
        return blocked_plan(
            "KILL_SWITCH_ACTIVE",
            "Kill switch is active; all order writes are blocked.".to_string(),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }
    if account.pause_entries {
        return blocked_plan(
            "ENTRIES_PAUSED",
            "New entries are paused (PAUSE_ENTRIES active).".to_string(),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }
    if !account.total_eq_usd.is_finite() || account.total_eq_usd <= 0.0 {
        return blocked_plan(
            "INVALID_ACCOUNT_EQUITY",
            "Account total_eq_usd must be finite and positive.".to_string(),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }

    // 2. Section 2.3 Graded Drawdown De-Risking & Circuit Breakers
    let live_risk = compute_portfolio_risk(account, positions);
    let dd_pct = effective_twr_dd_pct(account);

    if account.dd20_flatten_paused || dd_pct >= MAX_DRAWDOWN_HALT_PCT * 100.0 {
        return blocked_plan(
            "DD_20PCT_FLATTEN_AND_PAUSE",
            format!(
                "TWR drawdown {:.2}% >= {:.1}% redline (dd20_flatten_paused={}); all positions must flatten and new entries are latched paused until manual confirmation.",
                dd_pct,
                MAX_DRAWDOWN_HALT_PCT * 100.0,
                account.dd20_flatten_paused
            ),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }
    if dd_pct >= DD_TIER3_CLOSE_ONLY_PCT * 100.0 {
        return blocked_plan(
            "DD_15PCT_CLOSE_ONLY",
            format!(
                "TWR drawdown {:.2}% >= {:.1}% close-only threshold; new entries are blocked while exits/tightening remain active.",
                dd_pct,
                DD_TIER3_CLOSE_ONLY_PCT * 100.0
            ),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }
    if account.sl_streak_paused || account.consecutive_sl_36h >= 2 {
        return blocked_plan(
            "STOPLOSS_STREAK_36H_PAUSED",
            format!(
                "2 consecutive stop-losses within 36h (consecutive_sl_36h={}, sl_streak_paused={}); new entries are paused until review.",
                account.consecutive_sl_36h, account.sl_streak_paused
            ),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }
    if dd_pct >= DD_TIER2_APLUS_ONLY_PCT * 100.0 && !is_aplus {
        return blocked_plan(
            "DD_12PCT_APLUS_ONLY",
            format!(
                "TWR drawdown {:.2}% >= {:.1}% pre-brake threshold; non-A+ entries are blocked (only A+ setups permitted at halved risk).",
                dd_pct,
                DD_TIER2_APLUS_ONLY_PCT * 100.0
            ),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }

    let dd_mult = if portfolio_risk.dd_risk_mult > 0.0 {
        live_risk.dd_risk_mult.min(portfolio_risk.dd_risk_mult)
    } else {
        live_risk.dd_risk_mult
    };
    if dd_mult <= 0.0 {
        return blocked_plan(
            "DD_20PCT_FLATTEN_AND_PAUSE",
            "Portfolio drawdown risk multiplier is 0.0; new entries are halted.".to_string(),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }

    if !account.avail_usdt_usd.is_finite() || account.avail_usdt_usd <= 0.0 {
        return blocked_plan(
            "INSUFFICIENT_AVAILABLE_MARGIN",
            "Account avail_usdt_usd must be finite and positive.".to_string(),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }

    // 3. Universe Whitelist & Contract Spec Floor (Immutable Floor 4)
    let whitelisted = ACTIVE_SWAPS.iter().any(|s| s.inst_id == spec.inst_id);
    if !whitelisted
        || !spec.ct_val.is_finite()
        || spec.ct_val <= 0.0
        || !spec.lot_sz.is_finite()
        || spec.lot_sz <= 0.0
        || !spec.min_sz.is_finite()
        || spec.min_sz <= 0.0
        || !spec.tick_sz.is_finite()
        || spec.tick_sz <= 0.0
    {
        return blocked_plan(
            "NOT_WHITELISTED",
            format!(
                "Instrument '{}' is outside the 24 whitelisted GLOBAL_1X_SWAPS or has invalid contract specs.",
                spec.inst_id
            ),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }

    // 4. Duplicate Holding / In-Flight Check & Slot Caps (6 / 2 / 4 / 2 — P09)
    let already_holding = positions.iter().any(|p| {
        p.contracts.is_finite()
            && p.contracts > 0.0
            && (p.inst_id.trim() == spec.inst_id
                || find_instrument(p.inst_id.trim()).map(|s| s.inst_id) == Some(spec.inst_id))
    });
    if already_holding {
        return blocked_plan(
            "ALREADY_HOLDING_SYMBOL",
            format!("Already holding an open position on {}.", spec.inst_id),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }
    let in_flight = account.in_flight_open_symbols.iter().any(|sym| {
        let t = sym.trim();
        t == spec.inst_id || find_instrument(t).map(|s| s.inst_id) == Some(spec.inst_id)
    });
    if in_flight {
        return blocked_plan(
            "IN_FLIGHT_ORDER_EXISTS",
            format!("An in-flight open order already exists for {}.", spec.inst_id),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }

    let total_slots = portfolio_risk.total_slots.max(live_risk.total_slots);
    let crypto_slots = portfolio_risk.crypto_slots.max(live_risk.crypto_slots);
    let us_equity_slots = portfolio_risk.us_equity_slots.max(live_risk.us_equity_slots);
    let metals_slots = portfolio_risk.metals_slots.max(live_risk.metals_slots);

    if total_slots >= MAX_TOTAL_SLOTS {
        return blocked_plan(
            "MAX_TOTAL_SLOTS_REACHED",
            format!(
                "Total active slots ({}/{}) reached maximum.",
                total_slots, MAX_TOTAL_SLOTS
            ),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }
    match spec.group {
        AssetGroup::Crypto if crypto_slots >= MAX_CRYPTO_SLOTS => {
            return blocked_plan(
                "MAX_CRYPTO_SLOTS_REACHED",
                format!(
                    "Crypto slots ({}/{}) reached maximum.",
                    crypto_slots, MAX_CRYPTO_SLOTS
                ),
                0.0,
                sl_px,
                tp_px,
                0.0,
                0.0,
                0,
                0.0,
                0.0,
                0.0,
                0.0,
            );
        }
        AssetGroup::UsEquity if us_equity_slots >= MAX_US_EQUITY_SLOTS => {
            return blocked_plan(
                "MAX_US_EQUITY_SLOTS_REACHED",
                format!(
                    "US Equity slots ({}/{}) reached maximum.",
                    us_equity_slots, MAX_US_EQUITY_SLOTS
                ),
                0.0,
                sl_px,
                tp_px,
                0.0,
                0.0,
                0,
                0.0,
                0.0,
                0.0,
                0.0,
            );
        }
        AssetGroup::Metals if metals_slots >= MAX_METALS_SLOTS => {
            return blocked_plan(
                "MAX_METALS_SLOTS_REACHED",
                format!(
                    "Metals slots ({}/{}) reached maximum.",
                    metals_slots, MAX_METALS_SLOTS
                ),
                0.0,
                sl_px,
                tp_px,
                0.0,
                0.0,
                0,
                0.0,
                0.0,
                0.0,
                0.0,
            );
        }
        _ => {}
    }

    // 5. Microstructure Floor: Two-Sided Quote, Spread <= 15 bps, Slippage <= 15 bps
    if !quote.bid1.is_finite()
        || !quote.ask1.is_finite()
        || quote.bid1 <= 0.0
        || quote.ask1 < quote.bid1
    {
        return blocked_plan(
            "INVALID_QUOTE",
            format!(
                "Valid two-sided quote required for {} (bid1={}, ask1={}).",
                spec.inst_id, quote.bid1, quote.ask1
            ),
            0.0,
            sl_px,
            tp_px,
            0.0,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }

    let mid0 = 0.5 * (quote.bid1 + quote.ask1);
    let spread_bps = ((quote.ask1 - quote.bid1) / mid0) * 10_000.0;
    if spread_bps > MAX_NEW_ORDER_SPREAD_BPS + 1e-9 {
        return blocked_plan(
            "MAX_SPREAD_EXCEEDED",
            format!(
                "Top-of-book spread {:.2} bps > {:.1} bps cap.",
                spread_bps, MAX_NEW_ORDER_SPREAD_BPS
            ),
            0.0,
            sl_px,
            tp_px,
            spread_bps,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }

    let raw_limit_px = match desired_limit_px {
        None => match side {
            Side::Long => quote.ask1,
            Side::Short => quote.bid1,
        },
        Some(px) if px == 0.0 => match side {
            Side::Long => quote.ask1,
            Side::Short => quote.bid1,
        },
        Some(px) if px.is_finite() && px > 0.0 => px,
        Some(_) => {
            return blocked_plan(
                "INVALID_LIMIT_PRICE",
                "Desired limit_px must be finite and positive.".to_string(),
                0.0,
                sl_px,
                tp_px,
                spread_bps,
                0.0,
                0,
                0.0,
                0.0,
                0.0,
                0.0,
            );
        }
    };

    let rounded_limit_px = match side {
        Side::Long => floor_to_step(raw_limit_px, spec.tick_sz),
        Side::Short => ceil_to_step(raw_limit_px, spec.tick_sz),
    };
    if rounded_limit_px <= 0.0 {
        return blocked_plan(
            "INVALID_LIMIT_PRICE",
            "Tick-rounded limit_px is non-positive.".to_string(),
            0.0,
            sl_px,
            tp_px,
            spread_bps,
            0.0,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }

    let slippage_bps = side.sign() * ((rounded_limit_px - mid0) / mid0) * 10_000.0;
    if slippage_bps > MAX_NEW_ORDER_SLIPPAGE_BPS + 1e-9 {
        return blocked_plan(
            "MAX_SLIPPAGE_EXCEEDED",
            format!(
                "Arrival slippage {:.2} bps from mid0 ({}) > {:.1} bps cap.",
                slippage_bps, mid0, MAX_NEW_ORDER_SLIPPAGE_BPS
            ),
            rounded_limit_px,
            sl_px,
            tp_px,
            spread_bps,
            slippage_bps,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }

    // 6. Step 1 of Fixed 4-Step Sizing: Structural Stop-Loss Validation & Stop Distance
    if !sl_px.is_finite() || sl_px <= 0.0 {
        return blocked_plan(
            "INVALID_STOP_LOSS",
            "Stop-loss sl_px must be finite and positive.".to_string(),
            rounded_limit_px,
            sl_px,
            tp_px,
            spread_bps,
            slippage_bps,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }
    let rounded_sl_px = round_tick_nearest(sl_px, spec.tick_sz);
    let (t_scale, t_step_int) = step_scale(spec.tick_sz);
    let limit_ticks = ((rounded_limit_px * t_scale) / t_step_int).round();
    let sl_ticks = ((rounded_sl_px * t_scale) / t_step_int).round();
    let signed_dist_ticks = side.sign() * (limit_ticks - sl_ticks);
    let sl_dist_px = (signed_dist_ticks * t_step_int) / t_scale;

    if rounded_sl_px <= 0.0 || signed_dist_ticks <= 0.0 || sl_dist_px <= 0.0 {
        return blocked_plan(
            "INVALID_STOP_LOSS",
            format!(
                "Stop-loss ({}) must sit strictly on the protective side of limit_px ({}).",
                rounded_sl_px, rounded_limit_px
            ),
            rounded_limit_px,
            rounded_sl_px,
            tp_px,
            spread_bps,
            slippage_bps,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
    }
    if quote.mark_px.is_finite()
        && quote.mark_px > 0.0
        && side.sign() * (quote.mark_px - rounded_sl_px) <= 0.0
    {
        return blocked_plan(
            "STOP_ALREADY_TRIGGERED_AT_MARK",
            format!(
                "Stop-loss ({}) would trigger immediately against current mark_px ({}).",
                rounded_sl_px, quote.mark_px
            ),
            rounded_limit_px,
            rounded_sl_px,
            tp_px,
            spread_bps,
            slippage_bps,
            0,
            0.0,
            0.0,
            sl_dist_px / rounded_limit_px,
            0.0,
        );
    }

    let rounded_tp_px = match tp_px {
        None => None,
        Some(tp) if tp == 0.0 => None,
        Some(tp) if tp.is_finite() && tp > 0.0 => {
            let r_tp = round_tick_nearest(tp, spec.tick_sz);
            if side.sign() * (r_tp - rounded_limit_px) <= 0.0 {
                return blocked_plan(
                    "INVALID_TAKE_PROFIT",
                    format!(
                        "Take-profit ({}) must sit strictly on the profitable side of limit_px ({}).",
                        r_tp, rounded_limit_px
                    ),
                    rounded_limit_px,
                    rounded_sl_px,
                    Some(r_tp),
                    spread_bps,
                    slippage_bps,
                    0,
                    0.0,
                    0.0,
                    sl_dist_px / rounded_limit_px,
                    0.0,
                );
            }
            Some(r_tp)
        }
        Some(_) => {
            return blocked_plan(
                "INVALID_TAKE_PROFIT",
                "Take-profit tp_px must be finite and positive.".to_string(),
                rounded_limit_px,
                rounded_sl_px,
                tp_px,
                spread_bps,
                slippage_bps,
                0,
                0.0,
                0.0,
                sl_dist_px / rounded_limit_px,
                0.0,
            );
        }
    };

    // Secondary constraint pre-check at 1x isolated leverage: if stop loss > 20.0% of margin even at 1x, REJECT!
    let (stop_dist_pct_1x, margin_loss_1x, ok_1x) =
        margin_loss_within_cap(rounded_limit_px, rounded_sl_px, sl_dist_px, spec.tick_sz, 1);
    if !ok_1x {
        let (liq_1x, ratio_1x) = evaluate_liq_safety(rounded_limit_px, sl_dist_px, side, 1);
        return blocked_plan(
            "MARGIN_LOSS_CAP_EXCEEDED",
            format!(
                "Stop distance {:.2}% exceeds {:.1}% per-trade isolated margin loss ceiling even at 1x leverage.",
                stop_dist_pct_1x * 100.0,
                MAX_SINGLE_MARGIN_LOSS_PCT * 100.0
            ),
            rounded_limit_px,
            rounded_sl_px,
            rounded_tp_px,
            spread_bps,
            slippage_bps,
            0,
            liq_1x,
            ratio_1x,
            stop_dist_pct_1x,
            margin_loss_1x,
        );
    }

    // 7. Step 2 of Fixed 4-Step Sizing: Equity Risk Budget -> Target Notional (Strictly Floored to lot_sz)
    if !target_margin_usd.is_finite() || target_margin_usd < 0.0 {
        return blocked_plan(
            "INVALID_TARGET_MARGIN",
            "target_margin_usd must be finite and >= 0.".to_string(),
            rounded_limit_px,
            rounded_sl_px,
            rounded_tp_px,
            spread_bps,
            slippage_bps,
            0,
            0.0,
            0.0,
            stop_dist_pct_1x,
            0.0,
        );
    }
    if !risk_pct_cap.is_finite()
        || risk_pct_cap < 0.0
        || (risk_pct_cap == 0.0 && target_margin_usd <= 0.0)
    {
        return blocked_plan(
            "INVALID_RISK_BUDGET",
            "risk_pct_cap must be positive (or target_margin_usd > 0).".to_string(),
            rounded_limit_px,
            rounded_sl_px,
            rounded_tp_px,
            spread_bps,
            slippage_bps,
            0,
            0.0,
            0.0,
            stop_dist_pct_1x,
            0.0,
        );
    }

    // Primary single-trade equity risk ceiling with Section 2.3 DD graded caps:
    // - Normal (< 8% DD): routine <= 3.0%, A+ <= 4.5% (default 2.0% when risk_pct_cap == 0)
    // - DD >= 8%: single-trade risk cap lowered to <= 2.0% (even for A+)
    // - DD >= 12%: single-trade risk halved (0.5x -> <= 1.0%) and A+ only (enforced above)
    let tier_single_trade_cap = if dd_pct >= DD_TIER1_PCT * 100.0 {
        DD_TIER1_RISK_CAP_PCT
    } else if is_aplus {
        PERP_APLUS_CAP_PCT
    } else {
        PERP_ROUTINE_CAP_PCT
    };
    let requested_risk_pct = if risk_pct_cap > 0.0 {
        risk_pct_cap
    } else {
        PERP_DEFAULT_RISK_PCT
    };
    let mut trade_risk_cap_pct = requested_risk_pct.min(tier_single_trade_cap) * dd_mult;
    if dd_pct >= DD_TIER2_APLUS_ONLY_PCT * 100.0 {
        trade_risk_cap_pct = trade_risk_cap_pct.min(DD_TIER2_RISK_CAP_PCT);
    }

    let unit_notional_usd = rounded_limit_px * spec.ct_val;
    let unit_fee_usd = SWAP_TAKER_FEE_PER_SIDE * (rounded_limit_px + rounded_sl_px) * spec.ct_val;
    let unit_slip_usd = STOP_SLIPPAGE_BUFFER_RATE * rounded_sl_px * spec.ct_val;
    let unit_risk_usd = sl_dist_px * spec.ct_val + unit_fee_usd + unit_slip_usd;

    let step2_risk_usd = trade_risk_cap_pct * account.total_eq_usd;
    let step2_raw_contracts = step2_risk_usd / unit_risk_usd;
    let step2_floored_contracts = floor_to_step(step2_raw_contracts, spec.lot_sz);

    // 8. Step 3 of Fixed 4-Step Sizing: Select Highest Valid Integer Leverage in 1..=eff_max_lever
    // satisfying BOTH stop_dist_pct * L <= 20% AND liq_safety_ratio(L) >= 2.2
    let req_lev = if max_lever_req == 0 {
        MAX_STANDARD_LEVERAGE
    } else {
        max_lever_req
    };
    let dd_max_lev = if dd_pct >= DD_TIER1_PCT * 100.0 {
        DD_TIER1_MAX_LEVERAGE
    } else {
        MAX_STANDARD_LEVERAGE
    };
    let cap_lev = req_lev
        .min(spec.max_lever)
        .min(MAX_STANDARD_LEVERAGE)
        .min(dd_max_lev)
        .max(1);

    let mut chosen_lev = 0u32;
    let mut chosen_liq_px = 0.0_f64;
    let mut chosen_liq_ratio = 0.0_f64;
    let mut chosen_stop_dist_pct = stop_dist_pct_1x;
    let mut chosen_margin_loss_pct = margin_loss_1x;

    for lev in (1..=cap_lev).rev() {
        let (sd_pct, ml_pct, ml_ok) =
            margin_loss_within_cap(rounded_limit_px, rounded_sl_px, sl_dist_px, spec.tick_sz, lev);
        let (liq_px, ratio) = evaluate_liq_safety(rounded_limit_px, sl_dist_px, side, lev);
        chosen_liq_px = liq_px;
        chosen_liq_ratio = ratio;
        chosen_stop_dist_pct = sd_pct;
        chosen_margin_loss_pct = ml_pct;
        if ml_ok && ratio.is_finite() && ratio >= MIN_LIQ_SAFETY_RATIO {
            chosen_lev = lev;
            break;
        }
    }

    if chosen_lev == 0 {
        return blocked_plan(
            "NO_SAFE_LEVERAGE",
            format!(
                "Stop width {:.2}% fails liq_safety_ratio >= {:.1} or 20% margin loss cap even at 1x isolated leverage (ratio={:.2}).",
                stop_dist_pct_1x * 100.0,
                MIN_LIQ_SAFETY_RATIO,
                chosen_liq_ratio
            ),
            rounded_limit_px,
            rounded_sl_px,
            rounded_tp_px,
            spread_bps,
            slippage_bps,
            0,
            chosen_liq_px,
            chosen_liq_ratio,
            chosen_stop_dist_pct,
            chosen_margin_loss_pct,
        );
    }

    // Portfolio-level ceilings (cap contracts downward ONLY when a portfolio ceiling or available margin binds; NEVER scale up!)
    let cur_open_risk_pct = portfolio_risk.open_risk_pct.max(live_risk.open_risk_pct);
    if cur_open_risk_pct >= MAX_TOTAL_OPEN_RISK_PCT {
        return blocked_plan(
            "MAX_TOTAL_OPEN_RISK_EXCEEDED",
            format!(
                "Portfolio open risk {:.2}% is already at/above {:.1}% ceiling.",
                cur_open_risk_pct * 100.0,
                MAX_TOTAL_OPEN_RISK_PCT * 100.0
            ),
            rounded_limit_px,
            rounded_sl_px,
            rounded_tp_px,
            spread_bps,
            slippage_bps,
            chosen_lev,
            chosen_liq_px,
            chosen_liq_ratio,
            chosen_stop_dist_pct,
            chosen_margin_loss_pct,
        );
    }
    let rem_total_risk_pct = (MAX_TOTAL_OPEN_RISK_PCT - cur_open_risk_pct).max(0.0);

    // 20% MaxDD remaining headroom guard: prevent simultaneous stop-outs from piercing 20.0% MaxDD
    let cur_dd_frac = (dd_pct / 100.0).clamp(0.0, 1.0);
    let cur_mark_to_sl_pct = portfolio_risk
        .mark_to_sl_risk_pct
        .max(live_risk.mark_to_sl_risk_pct);
    let rem_dd_open_pct = MAX_DD_HEADROOM_CEIL_PCT - cur_dd_frac - cur_open_risk_pct;
    let rem_dd_twr_pct = if 1.0 - cur_dd_frac > 1e-9 {
        ((MAX_DD_HEADROOM_CEIL_PCT - cur_dd_frac) / (1.0 - cur_dd_frac)) - cur_mark_to_sl_pct
    } else {
        0.0
    };
    let rem_dd_headroom_pct = rem_dd_open_pct.min(rem_dd_twr_pct);
    if rem_dd_headroom_pct <= 0.0 {
        return blocked_plan(
            "MAX_DD_HEADROOM_EXCEEDED",
            format!(
                "Remaining drawdown headroom exhausted (current DD {:.2}%, open risk {:.2}%, mark-to-SL {:.2}% >= {:.1}% MaxDD guard).",
                dd_pct,
                cur_open_risk_pct * 100.0,
                cur_mark_to_sl_pct * 100.0,
                MAX_DD_HEADROOM_CEIL_PCT * 100.0
            ),
            rounded_limit_px,
            rounded_sl_px,
            rounded_tp_px,
            spread_bps,
            slippage_bps,
            chosen_lev,
            chosen_liq_px,
            chosen_liq_ratio,
            chosen_stop_dist_pct,
            chosen_margin_loss_pct,
        );
    }

    let cur_same_side_beta_pct = match side {
        Side::Long => portfolio_risk
            .crypto_beta_long_pct
            .max(live_risk.crypto_beta_long_pct),
        Side::Short => portfolio_risk
            .crypto_beta_short_pct
            .max(live_risk.crypto_beta_short_pct),
    };
    if spec.is_crypto_beta && cur_same_side_beta_pct >= MAX_CRYPTO_BETA_SAME_SIDE_PCT {
        return blocked_plan(
            "CRYPTO_BETA_CAP_EXCEEDED",
            format!(
                "Same-side CRYPTO_BETA open risk {:.2}% is already at/above {:.1}% ceiling.",
                cur_same_side_beta_pct * 100.0,
                MAX_CRYPTO_BETA_SAME_SIDE_PCT * 100.0
            ),
            rounded_limit_px,
            rounded_sl_px,
            rounded_tp_px,
            spread_bps,
            slippage_bps,
            chosen_lev,
            chosen_liq_px,
            chosen_liq_ratio,
            chosen_stop_dist_pct,
            chosen_margin_loss_pct,
        );
    }
    let rem_beta_risk_pct = if spec.is_crypto_beta {
        (MAX_CRYPTO_BETA_SAME_SIDE_PCT - cur_same_side_beta_pct).max(0.0)
    } else {
        f64::INFINITY
    };

    // Total Margin Utilization <= 70.0% of total_eq_usd
    let cur_used_margin_usd = portfolio_risk
        .used_margin_usd
        .max(live_risk.used_margin_usd);
    let max_total_margin_usd = MAX_TOTAL_MARGIN_PCT * account.total_eq_usd;
    if cur_used_margin_usd >= max_total_margin_usd {
        return blocked_plan(
            "MAX_TOTAL_MARGIN_EXCEEDED",
            format!(
                "Existing used margin ${:.2} ({:.1}%) is already at/above {:.1}% total margin ceiling.",
                cur_used_margin_usd,
                (cur_used_margin_usd / account.total_eq_usd) * 100.0,
                MAX_TOTAL_MARGIN_PCT * 100.0
            ),
            rounded_limit_px,
            rounded_sl_px,
            rounded_tp_px,
            spread_bps,
            slippage_bps,
            chosen_lev,
            chosen_liq_px,
            chosen_liq_ratio,
            chosen_stop_dist_pct,
            chosen_margin_loss_pct,
        );
    }
    let rem_total_margin_usd = (max_total_margin_usd - cur_used_margin_usd).max(0.0);

    let lev_f = chosen_lev as f64;
    let unit_margin_usd = unit_notional_usd / lev_f;
    let avail_margin_cap_usd = account.avail_usdt_usd * AVAIL_MARGIN_UTILIZATION_CAP;

    let portfolio_risk_budget_usd = rem_total_risk_pct
        .min(rem_dd_headroom_pct)
        .min(rem_beta_risk_pct)
        * account.total_eq_usd;
    let qty_by_portfolio_risk = portfolio_risk_budget_usd / unit_risk_usd;
    let qty_by_total_margin = rem_total_margin_usd / unit_margin_usd;
    let qty_by_avail_margin = avail_margin_cap_usd / unit_margin_usd;

    // Strictly cap Step 2 contracts downward ONLY when portfolio risk/margin or available USDT binds (NEVER scale up!)
    let raw_contracts = step2_floored_contracts
        .min(qty_by_portfolio_risk)
        .min(qty_by_total_margin)
        .min(qty_by_avail_margin);

    let (lot_scale, lot_step_int) = step_scale(spec.lot_sz);
    let floored_contracts = floor_to_step(raw_contracts, spec.lot_sz);
    let mut lot_units = ((floored_contracts * lot_scale) / lot_step_int).round() as i64;

    let cur_open_risk_usd = cur_open_risk_pct * account.total_eq_usd;
    let cur_same_side_beta_usd = cur_same_side_beta_pct * account.total_eq_usd;

    // Formal 0%-overage post-condition loop (checking both pre-fill and post-entry-fee/mark-slippage equity denominators!)
    while lot_units > 0 {
        let c = (lot_units as f64 * lot_step_int) / lot_scale;
        let n_usd = c * unit_notional_usd;
        let m_usd = n_usd / lev_f;
        let r_usd = c * unit_risk_usd;
        let r_pct = r_usd / account.total_eq_usd;
        let nom_loss_pct = (c * sl_dist_px * spec.ct_val) / account.total_eq_usd;

        let entry_fee_usd = SWAP_TAKER_FEE_PER_SIDE * n_usd;
        let mark_adverse_usd = if quote.mark_px.is_finite() && quote.mark_px > 0.0 {
            (side.sign() * (rounded_limit_px - quote.mark_px)).max(0.0) * c * spec.ct_val
        } else {
            0.0
        };
        let post_eq_usd = (account.total_eq_usd - entry_fee_usd - mark_adverse_usd).max(1e-9);

        let over_trade_risk = r_pct > trade_risk_cap_pct || nom_loss_pct > trade_risk_cap_pct;
        let over_margin_loss = m_usd <= 0.0 || (r_usd / m_usd) > MAX_SINGLE_MARGIN_LOSS_PCT;
        let over_total_risk = (cur_open_risk_usd + r_usd) / post_eq_usd > MAX_TOTAL_OPEN_RISK_PCT;
        let over_dd_headroom = (cur_dd_frac + (cur_open_risk_usd + r_usd) / post_eq_usd
            > MAX_DD_HEADROOM_CEIL_PCT)
            || (cur_dd_frac + (1.0 - cur_dd_frac) * (cur_mark_to_sl_pct + r_usd / post_eq_usd)
                > MAX_DD_HEADROOM_CEIL_PCT);
        let over_beta_risk = spec.is_crypto_beta
            && ((cur_same_side_beta_usd + r_usd) / post_eq_usd > MAX_CRYPTO_BETA_SAME_SIDE_PCT);
        let over_total_margin =
            (cur_used_margin_usd + m_usd) / post_eq_usd > MAX_TOTAL_MARGIN_PCT;
        let over_avail = m_usd > avail_margin_cap_usd;

        if !over_trade_risk
            && !over_margin_loss
            && !over_total_risk
            && !over_dd_headroom
            && !over_beta_risk
            && !over_total_margin
            && !over_avail
        {
            break;
        }
        lot_units -= 1;
    }

    let contracts = if lot_units > 0 {
        (lot_units as f64 * lot_step_int) / lot_scale
    } else {
        0.0
    };

    if contracts + 1e-12 < spec.min_sz || lot_units <= 0 {
        let min_notional_usd = spec.min_sz * unit_notional_usd;
        let min_risk_usd = spec.min_sz * unit_risk_usd;
        let min_margin_usd = min_notional_usd / lev_f;
        let min_fee_usd = SWAP_TAKER_FEE_PER_SIDE * min_notional_usd;
        let min_mark_adv_usd = if quote.mark_px.is_finite() && quote.mark_px > 0.0 {
            (side.sign() * (rounded_limit_px - quote.mark_px)).max(0.0) * spec.min_sz * spec.ct_val
        } else {
            0.0
        };
        let post_min_eq_usd = (account.total_eq_usd - min_fee_usd - min_mark_adv_usd).max(1e-9);
        let min_risk_pct = min_risk_usd / post_min_eq_usd;

        if (cur_open_risk_usd + min_risk_usd) / post_min_eq_usd > MAX_TOTAL_OPEN_RISK_PCT {
            return blocked_plan(
                "MAX_TOTAL_OPEN_RISK_EXCEEDED",
                format!(
                    "Minimum size ({} {}) requires {:.2}% risk, exceeding {:.1}% total open risk cap (current {:.2}%).",
                    spec.min_sz,
                    spec.inst_id,
                    min_risk_pct * 100.0,
                    MAX_TOTAL_OPEN_RISK_PCT * 100.0,
                    cur_open_risk_pct * 100.0
                ),
                rounded_limit_px,
                rounded_sl_px,
                rounded_tp_px,
                spread_bps,
                slippage_bps,
                chosen_lev,
                chosen_liq_px,
                chosen_liq_ratio,
                chosen_stop_dist_pct,
                chosen_margin_loss_pct,
            );
        }
        if (cur_dd_frac + (cur_open_risk_usd + min_risk_usd) / post_min_eq_usd
            > MAX_DD_HEADROOM_CEIL_PCT)
            || (cur_dd_frac + (1.0 - cur_dd_frac) * (cur_mark_to_sl_pct + min_risk_pct)
                > MAX_DD_HEADROOM_CEIL_PCT)
        {
            return blocked_plan(
                "MAX_DD_HEADROOM_EXCEEDED",
                format!(
                    "Minimum size ({} {}) requires {:.2}% risk, piercing {:.1}% MaxDD headroom guard at {:.2}% DD.",
                    spec.min_sz,
                    spec.inst_id,
                    min_risk_pct * 100.0,
                    MAX_DD_HEADROOM_CEIL_PCT * 100.0,
                    dd_pct
                ),
                rounded_limit_px,
                rounded_sl_px,
                rounded_tp_px,
                spread_bps,
                slippage_bps,
                chosen_lev,
                chosen_liq_px,
                chosen_liq_ratio,
                chosen_stop_dist_pct,
                chosen_margin_loss_pct,
            );
        }
        if spec.is_crypto_beta
            && (cur_same_side_beta_usd + min_risk_usd) / post_min_eq_usd
                > MAX_CRYPTO_BETA_SAME_SIDE_PCT
        {
            return blocked_plan(
                "CRYPTO_BETA_CAP_EXCEEDED",
                format!(
                    "Minimum size ({} {}) requires {:.2}% risk, exceeding {:.1}% same-side CRYPTO_BETA cap (current {:.2}%).",
                    spec.min_sz,
                    spec.inst_id,
                    min_risk_pct * 100.0,
                    MAX_CRYPTO_BETA_SAME_SIDE_PCT * 100.0,
                    cur_same_side_beta_pct * 100.0
                ),
                rounded_limit_px,
                rounded_sl_px,
                rounded_tp_px,
                spread_bps,
                slippage_bps,
                chosen_lev,
                chosen_liq_px,
                chosen_liq_ratio,
                chosen_stop_dist_pct,
                chosen_margin_loss_pct,
            );
        }
        if (cur_used_margin_usd + min_margin_usd) / post_min_eq_usd > MAX_TOTAL_MARGIN_PCT {
            return blocked_plan(
                "MAX_TOTAL_MARGIN_EXCEEDED",
                format!(
                    "Minimum size ({} {}) requires ${:.2} margin, exceeding {:.1}% total margin cap (existing ${:.2}).",
                    spec.min_sz,
                    spec.inst_id,
                    min_margin_usd,
                    MAX_TOTAL_MARGIN_PCT * 100.0,
                    cur_used_margin_usd
                ),
                rounded_limit_px,
                rounded_sl_px,
                rounded_tp_px,
                spread_bps,
                slippage_bps,
                chosen_lev,
                chosen_liq_px,
                chosen_liq_ratio,
                chosen_stop_dist_pct,
                chosen_margin_loss_pct,
            );
        }
        if min_margin_usd > avail_margin_cap_usd {
            return blocked_plan(
                "INSUFFICIENT_AVAILABLE_MARGIN",
                format!(
                    "Minimum size ({} {}) requires ${:.2} margin > ${:.2} spendable USDT cap.",
                    spec.min_sz, spec.inst_id, min_margin_usd, avail_margin_cap_usd
                ),
                rounded_limit_px,
                rounded_sl_px,
                rounded_tp_px,
                spread_bps,
                slippage_bps,
                chosen_lev,
                chosen_liq_px,
                chosen_liq_ratio,
                chosen_stop_dist_pct,
                chosen_margin_loss_pct,
            );
        }
        return blocked_plan(
            "BELOW_MIN_SIZE",
            format!(
                "Discrete floored contracts ({}) < exchange min_sz ({}) for {}.",
                contracts, spec.min_sz, spec.inst_id
            ),
            rounded_limit_px,
            rounded_sl_px,
            rounded_tp_px,
            spread_bps,
            slippage_bps,
            chosen_lev,
            chosen_liq_px,
            chosen_liq_ratio,
            chosen_stop_dist_pct,
            chosen_margin_loss_pct,
        );
    }

    let notional_usd = contracts * unit_notional_usd;
    let margin_usd = notional_usd / lev_f;
    let risk_usd = contracts * unit_risk_usd;
    let risk_pct = risk_usd / account.total_eq_usd;

    // 9. Step 4 of Fixed 4-Step Sizing: $55-$120+ is soft expectation ONLY
    let wide_stop_warning = margin_usd < MIN_TARGET_MARGIN_WARN_USD;

    SizingPlan {
        allowed: true,
        block_code: String::new(),
        block_reason: String::new(),
        contracts,
        leverage: chosen_lev,
        limit_px: rounded_limit_px,
        sl_px: rounded_sl_px,
        tp_px: rounded_tp_px,
        notional_usd,
        margin_usd,
        risk_usd,
        risk_pct,
        liq_px: chosen_liq_px,
        liq_safety_ratio: chosen_liq_ratio,
        spread_bps,
        slippage_bps,
        wide_stop_warning,
        stop_dist_pct: chosen_stop_dist_pct,
        margin_loss_pct: chosen_margin_loss_pct,
    }
}

/// Fail-open validation for risk-reducing actions (`CLOSE`, `FULL_CLOSE`, `MOVE_SL`, `REPAIR_SL`).
/// Bypasses `pause_entries`, `twr_dd_pct >= 15% / 20%`, `dd20_flatten_paused`, `sl_streak_paused`,
/// slot/beta/margin caps, and spread caps; blocked ONLY by `account.kill_switch`, missing/empty position,
/// invalid parameters, SL relaxation, or V10-prohibited partial position reductions (`close_fraction < 1.0`).
pub fn validate_risk_reducing_action(
    action: &str, // "CLOSE" | "FULL_CLOSE" | "MOVE_SL" | "REPAIR_SL" (partial "REDUCE" / "PARTIAL_CLOSE" banned in V10!)
    account: &AccountState,
    pos: Option<&OpenPosition>,
    new_sl_px: Option<f64>,
    close_fraction: Option<f64>,
) -> Result<(), String> {
    if account.kill_switch {
        return Err(
            "KILL_SWITCH_ACTIVE: all exchange writes are blocked while kill_switch is active."
                .to_string(),
        );
    }

    let act = action.trim().to_ascii_uppercase();
    match act.as_str() {
        "CLOSE" | "FULL_CLOSE" | "CLOSE_PERP" => {
            let p = pos.ok_or_else(|| {
                "NO_OPEN_POSITION: cannot close without a verified open position.".to_string()
            })?;
            if !p.contracts.is_finite() || p.contracts <= 0.0 {
                return Err("NO_OPEN_POSITION: position has zero contracts.".to_string());
            }
            if let Some(frac) = close_fraction {
                // Allow 0.0 (omitted Go float64 default meaning full close) or 1.0 (100% full close); ban (0.0, 1.0) partial closes!
                if !frac.is_finite() || frac < 0.0 || frac > 1.0 + 1e-9 {
                    return Err(format!(
                        "INVALID_CLOSE_FRACTION: close_fraction ({}) must be 1.0 (or 0.0 omitted default).",
                        frac
                    ));
                }
                if frac > 0.0 && frac < 1.0 - 1e-9 {
                    return Err(format!(
                        "PARTIAL_CLOSE_PROHIBITED: V10 Section 3.2 prohibits midway partial position reductions (close_fraction={}); only 100% FULL_CLOSE is permitted.",
                        frac
                    ));
                }
            }
            Ok(())
        }
        "REDUCE" | "PARTIAL_CLOSE" | "REDUCE_PERP" => Err(format!(
            "PARTIAL_CLOSE_PROHIBITED: V10 Section 3.2 prohibits midway partial position reductions (action='{}', close_fraction={:?}); only 100% FULL_CLOSE is permitted.",
            action, close_fraction
        )),
        "MOVE_SL" => {
            let p = pos.ok_or_else(|| {
                "NO_OPEN_POSITION: cannot move SL without a verified open position.".to_string()
            })?;
            if !p.contracts.is_finite() || p.contracts <= 0.0 {
                return Err("NO_OPEN_POSITION: position has zero contracts.".to_string());
            }
            let target_sl = new_sl_px.ok_or_else(|| {
                "MISSING_NEW_SL_PX: new_sl_px is required for MOVE_SL.".to_string()
            })?;
            if !target_sl.is_finite() || target_sl <= 0.0 {
                return Err("INVALID_SL_PX: new_sl_px must be finite and positive.".to_string());
            }
            if p.mark_px.is_finite()
                && p.mark_px > 0.0
                && p.side.sign() * (p.mark_px - target_sl) <= 0.0
            {
                return Err(format!(
                    "STOP_ALREADY_TRIGGERED_AT_MARK: target SL ({}) must sit strictly on the protective side of mark_px ({}) for {} {}.",
                    target_sl,
                    p.mark_px,
                    p.side.as_str(),
                    p.inst_id
                ));
            }
            if p.current_sl_px.is_finite() && p.current_sl_px > 0.0 {
                let delta = p.side.sign() * (target_sl - p.current_sl_px);
                if delta < 0.0 {
                    return Err(format!(
                        "SL_RELAXATION_BLOCKED: cannot relax {} SL on {} from {} to {}.",
                        p.side.as_str(),
                        p.inst_id,
                        p.current_sl_px,
                        target_sl
                    ));
                }
            } else {
                // When current_sl_px <= 0, forbid disguising an unsafe/relaxed stop as MOVE_SL:
                // enforce initial_risk_dist_px floor (if known), <= 20% margin loss, and liq_safety_ratio >= 2.2!
                let ref_px = if p.entry_px.is_finite() && p.entry_px > 0.0 {
                    p.entry_px
                } else if p.mark_px.is_finite() && p.mark_px > 0.0 {
                    p.mark_px
                } else {
                    0.0
                };
                if p.entry_px.is_finite()
                    && p.entry_px > 0.0
                    && p.initial_risk_dist_px.is_finite()
                    && p.initial_risk_dist_px > 0.0
                {
                    let init_sl = p.entry_px - p.side.sign() * p.initial_risk_dist_px;
                    if init_sl > 0.0 && p.side.sign() * (target_sl - init_sl) < -1e-9 {
                        return Err(format!(
                            "SL_RELAXATION_BLOCKED: MOVE_SL target ({}) on {} is wider than initial structural SL ({}).",
                            target_sl, p.inst_id, init_sl
                        ));
                    }
                }
                if ref_px > 0.0 {
                    let sl_dist_px = p.side.sign() * (ref_px - target_sl);
                    if sl_dist_px > 0.0 {
                        let lev = if p.leverage >= 1 {
                            p.leverage.min(MAX_STANDARD_LEVERAGE)
                        } else {
                            1
                        };
                        let tick_sz = find_instrument(p.inst_id.trim())
                            .map(|s| s.tick_sz)
                            .unwrap_or(0.01);
                        let (_, ml_pct, ml_ok) =
                            margin_loss_within_cap(ref_px, target_sl, sl_dist_px, tick_sz, lev);
                        if !ml_ok {
                            return Err(format!(
                                "MARGIN_LOSS_CAP_EXCEEDED: MOVE_SL without prior SL on {} implies {:.2}% margin loss at {}x (> {:.1}% cap).",
                                p.inst_id,
                                ml_pct * 100.0,
                                lev,
                                MAX_SINGLE_MARGIN_LOSS_PCT * 100.0
                            ));
                        }
                        let (_, ratio) = evaluate_liq_safety(ref_px, sl_dist_px, p.side, lev);
                        if !ratio.is_finite() || ratio < MIN_LIQ_SAFETY_RATIO {
                            return Err(format!(
                                "NO_SAFE_LEVERAGE: MOVE_SL without prior SL on {} has liq_safety_ratio {:.2} < {:.1} at {}x.",
                                p.inst_id, ratio, MIN_LIQ_SAFETY_RATIO, lev
                            ));
                        }
                    }
                }
            }
            Ok(())
        }
        "REPAIR_SL" => {
            let p = pos.ok_or_else(|| {
                "NO_OPEN_POSITION: cannot repair SL without a verified open position.".to_string()
            })?;
            if !p.contracts.is_finite() || p.contracts <= 0.0 {
                return Err("NO_OPEN_POSITION: position has zero contracts.".to_string());
            }
            let target_sl = new_sl_px.ok_or_else(|| {
                "MISSING_NEW_SL_PX: new_sl_px is required for REPAIR_SL.".to_string()
            })?;
            if !target_sl.is_finite() || target_sl <= 0.0 {
                return Err("INVALID_SL_PX: new_sl_px must be finite and positive.".to_string());
            }
            if p.mark_px.is_finite()
                && p.mark_px > 0.0
                && p.side.sign() * (p.mark_px - target_sl) <= 0.0
            {
                return Err(format!(
                    "STOP_ALREADY_TRIGGERED_AT_MARK: REPAIR_SL target ({}) must sit strictly on the protective side of mark_px ({}) for {} {}.",
                    target_sl,
                    p.mark_px,
                    p.side.as_str(),
                    p.inst_id
                ));
            }
            // If position is already 100% covered by a live SL, forbid disguising an SL relaxation as REPAIR_SL
            let already_covered = p.current_sl_px.is_finite()
                && p.current_sl_px > 0.0
                && p.sl_covered_contracts.is_finite()
                && (p.sl_covered_contracts + 1e-6 >= p.contracts);
            if already_covered && p.side.sign() * (target_sl - p.current_sl_px) < 0.0 {
                return Err(format!(
                    "SL_RELAXATION_BLOCKED: position {} already has full SL coverage at {}; cannot relax to {}.",
                    p.inst_id, p.current_sl_px, target_sl
                ));
            }
            // Keep REPAIR_SL fail-open for gapped marks, but forbid placing SL at/beyond isolated liquidation price when solvent
            let ref_entry = if p.entry_px.is_finite() && p.entry_px > 0.0 {
                p.entry_px
            } else if p.mark_px.is_finite() && p.mark_px > 0.0 {
                p.mark_px
            } else {
                0.0
            };
            if ref_entry > 0.0 {
                let lev = if p.leverage >= 1 {
                    p.leverage.min(MAX_STANDARD_LEVERAGE)
                } else {
                    MAX_STANDARD_LEVERAGE
                };
                let (liq_px, _) =
                    evaluate_liq_safety(ref_entry, (ref_entry * 0.01).max(1e-8), p.side, lev);
                let mark_is_solvent = !p.mark_px.is_finite()
                    || p.mark_px <= 0.0
                    || p.side.sign() * (p.mark_px - liq_px) > 0.0;
                if liq_px > 0.0 && mark_is_solvent && p.side.sign() * (target_sl - liq_px) <= 0.0 {
                    return Err(format!(
                        "SL_PAST_LIQUIDATION_PRICE: REPAIR_SL target ({}) on {} sits at or beyond isolated liquidation price ({:.4}) at {}x.",
                        target_sl, p.inst_id, liq_px, lev
                    ));
                }
            }
            Ok(())
        }
        _ => Err(format!(
            "NOT_RISK_REDUCING_ACTION: action '{}' is not a valid risk-reducing action.",
            action
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ExitProfile;

    fn sample_account() -> AccountState {
        AccountState {
            total_eq_usd: 1_000.0,
            avail_usdt_usd: 1_000.0,
            unit_nav: 1.0,
            peak_unit_nav: 1.0,
            twr_dd_pct: 1.0,
            ..AccountState::default()
        }
    }

    fn sample_quote(inst_id: &str, mid: f64, spread_bps: f64) -> LiveQuote {
        let half = mid * (spread_bps / 20_000.0);
        LiveQuote {
            inst_id: inst_id.to_string(),
            bid1: mid - half,
            ask1: mid + half,
            bid_sz1: 100.0,
            ask_sz1: 100.0,
            depth5_bid_usd: 200_000.0,
            depth5_ask_usd: 200_000.0,
            mark_px: mid,
            last_px: mid,
            open_24h: mid,
            funding_rate: 0.0001,
            ts_ms: 1_700_000_000_000,
        }
    }

    fn sample_pos(
        inst_id: &str,
        side: Side,
        contracts: f64,
        entry_px: f64,
        sl_px: f64,
        covered: f64,
        leverage: u32,
    ) -> OpenPosition {
        let ct_val = find_instrument(inst_id).map(|s| s.ct_val).unwrap_or(1.0);
        let margin_usd = (entry_px * contracts * ct_val) / (leverage.max(1) as f64);
        OpenPosition {
            inst_id: inst_id.to_string(),
            side,
            contracts,
            entry_px,
            mark_px: entry_px,
            current_sl_px: sl_px,
            current_tp_px: None,
            initial_risk_dist_px: (entry_px - sl_px).abs(),
            best_px: entry_px,
            worst_px: entry_px,
            sl_covered_contracts: covered,
            sl_algo_id: "algo_1".to_string(),
            partial_harvest_done: false,
            opened_at_ms: 1_700_000_000_000,
            profile: ExitProfile::RunnerPure,
            stall_hours_limit: 16.0,
            custom_wake_above_px: None,
            custom_wake_below_px: None,
            leverage,
            margin_usd,
            ..OpenPosition::default()
        }
    }

    #[test]
    fn test_v10_section_2_2_fixed_4_step_sizing_and_margin_loss_20pct() {
        let acct = sample_account(); // $1,000 equity
        let snap = compute_portfolio_risk(&acct, &[]);
        let spy = find_instrument("SPY-USDT-SWAP").unwrap();
        let q = sample_quote("SPY-USDT-SWAP", 500.0, 2.0); // bid=499.95, ask=500.05

        // 1) 3.0% stop ($500 -> $485): 0.03 * 5 = 15% <= 20% => selects 5x!
        // Notice target_margin_usd=95.0 MUST NOT cap notional/margin down when 2.5% risk ($25 / 3% = ~$833 notional => ~$166 margin > $95)!
        let p_3pct = solve_entry_sizing(
            spy,
            Side::Long,
            &q,
            Some(500.00),
            485.00,
            None,
            95.0,
            0.025,
            false,
            5,
            &acct,
            &[],
            &snap,
        );
        assert!(p_3pct.allowed, "3% stop must be allowed: {}", p_3pct.block_reason);
        assert_eq!(p_3pct.leverage, 5, "3% stop must select 5x leverage");
        assert!((p_3pct.stop_dist_pct - 0.03).abs() < 1e-9);
        assert!(p_3pct.margin_loss_pct <= MAX_SINGLE_MARGIN_LOSS_PCT);
        assert!(p_3pct.risk_usd / p_3pct.margin_usd <= MAX_SINGLE_MARGIN_LOSS_PCT);
        assert!(p_3pct.risk_pct <= 0.025);
        assert!(
            p_3pct.margin_usd > 120.0,
            "Step 2/4 must size strictly from risk_usd / stop_dist without artificial $95 margin cap (got ${:.2})",
            p_3pct.margin_usd
        );
        assert!(!p_3pct.wide_stop_warning);

        // 2) 3.8% stop ($500 -> $481): eff loss ~3.95% * 5 = 19.75% <= 20% => 5x;
        //    4.2% stop ($500 -> $479): > 4.0% => steps down to 4x so realized margin loss <= 20%!
        let p_38pct = solve_entry_sizing(
            spy,
            Side::Long,
            &q,
            Some(500.00),
            481.00,
            None,
            0.0,
            0.020,
            false,
            5,
            &acct,
            &[],
            &snap,
        );
        assert!(p_38pct.allowed);
        assert_eq!(p_38pct.leverage, 5);
        assert!(p_38pct.margin_loss_pct <= 0.20);
        assert!(p_38pct.risk_usd / p_38pct.margin_usd <= 0.20);

        let p_42pct = solve_entry_sizing(
            spy,
            Side::Long,
            &q,
            Some(500.00),
            479.00,
            None,
            0.0,
            0.020,
            false,
            5,
            &acct,
            &[],
            &snap,
        );
        assert!(p_42pct.allowed);
        assert_eq!(p_42pct.leverage, 4, "4.2% stop must step down to 4x so margin loss <= 20%");
        assert!(p_42pct.margin_loss_pct <= 0.20);
        assert!(p_42pct.risk_usd / p_42pct.margin_usd <= 0.20);

        // 3) 8.0% stop ($500 -> $460): 0.20 / 0.0815 = 2.45 => highest integer leverage is 2x!
        // On a $350 equity account at 2.0% risk, margin < $55 => wide_stop_warning = true, never inflated to $55!
        let small_acct = AccountState {
            total_eq_usd: 350.0,
            avail_usdt_usd: 350.0,
            ..sample_account()
        };
        let small_snap = compute_portfolio_risk(&small_acct, &[]);
        let p_8pct = solve_entry_sizing(
            spy,
            Side::Long,
            &q,
            Some(500.00),
            460.00,
            None,
            95.0,
            0.020,
            false,
            5,
            &small_acct,
            &[],
            &small_snap,
        );
        assert!(p_8pct.allowed);
        assert_eq!(p_8pct.leverage, 2, "8% stop must select 2x leverage (<= 2.5x)");
        assert!(p_8pct.margin_loss_pct <= 0.20);
        assert!(p_8pct.risk_usd / p_8pct.margin_usd <= 0.20);
        assert!(p_8pct.margin_usd < 55.0);
        assert!(p_8pct.wide_stop_warning, "margin < $55 must set wide_stop_warning without inflating risk");
        assert!(p_8pct.risk_pct <= 0.020);

        // 4) > 20.0% stop ($500 -> $395 = 21% stop): even at 1x leverage stop_dist_pct > 20% => REJECT with MARGIN_LOSS_CAP_EXCEEDED!
        let p_21pct = solve_entry_sizing(
            spy,
            Side::Long,
            &q,
            Some(500.00),
            395.00,
            None,
            0.0,
            0.030,
            false,
            5,
            &acct,
            &[],
            &snap,
        );
        assert!(!p_21pct.allowed);
        assert_eq!(p_21pct.block_code, "MARGIN_LOSS_CAP_EXCEEDED");
    }

    #[test]
    fn test_v10_section_2_1_portfolio_ceilings_slots_margin70_risk12_beta9_be_lock() {
        let acct = sample_account(); // $1,000 equity
        let btc = find_instrument("BTC-USDT-SWAP").unwrap();
        let eth = find_instrument("ETH-USDT-SWAP").unwrap();
        let sol = find_instrument("SOL-USDT-SWAP").unwrap();
        let nvda = find_instrument("NVDA-USDT-SWAP").unwrap();
        let mstr = find_instrument("MSTR-USDT-SWAP").unwrap();

        let q_btc = sample_quote("BTC-USDT-SWAP", 100_000.0, 2.0);
        let q_eth = sample_quote("ETH-USDT-SWAP", 3_000.0, 2.0);
        let q_sol = sample_quote("SOL-USDT-SWAP", 200.0, 2.0);
        let q_nvda = sample_quote("NVDA-USDT-SWAP", 140.0, 2.0);
        let q_mstr = sample_quote("MSTR-USDT-SWAP", 400.0, 2.0);

        // A. BE-lock zero-risk verification:
        // 1 tick above entry (100,000.1 on 100,000) does NOT cover 13 bps RT fees+slippage => open_risk_usd > 0!
        let pos_btc_1tick = sample_pos("BTC-USDT-SWAP", Side::Long, 1.0, 100_000.0, 100_000.1, 1.0, 5);
        let snap_1tick = compute_portfolio_risk(&acct, &[pos_btc_1tick]);
        assert!(
            snap_1tick.open_risk_usd > 0.0,
            "1-tick above entry must NOT zero risk before breakeven+fees+slippage is covered"
        );

        // +20 bps above entry (100,200 on 100,000) with 100% SL coverage => 0.0 open risk!
        let pos_btc_be = sample_pos("BTC-USDT-SWAP", Side::Long, 1.0, 100_000.0, 100_200.0, 1.0, 5);
        let snap_be = compute_portfolio_risk(&acct, &[pos_btc_be.clone()]);
        assert_eq!(snap_be.open_risk_usd, 0.0);
        assert_eq!(snap_be.crypto_beta_long_pct, 0.0);

        // Missing even 0.01 lot of SL coverage (0.99 covered of 1.00) => NOT 100% covered => open_risk_usd > 0!
        let pos_btc_partial_cov = sample_pos("BTC-USDT-SWAP", Side::Long, 1.0, 100_000.0, 100_200.0, 0.99, 5);
        let snap_partial_cov = compute_portfolio_risk(&acct, &[pos_btc_partial_cov]);
        assert!(snap_partial_cov.open_risk_usd > 0.0);

        // B. Crypto slots <= 2: holding BTC + ETH blocks SOL!
        let pos_eth = sample_pos("ETH-USDT-SWAP", Side::Long, 1.0, 3_000.0, 3_010.0, 1.0, 5);
        let snap_2crypto = compute_portfolio_risk(&acct, &[pos_btc_be.clone(), pos_eth]);
        let p_sol = solve_entry_sizing(
            sol, Side::Long, &q_sol, Some(200.0), 194.0, None, 0.0, 0.020, false, 5,
            &acct, &[pos_btc_be], &snap_2crypto,
        );
        assert!(!p_sol.allowed);
        assert_eq!(p_sol.block_code, "MAX_CRYPTO_SLOTS_REACHED");

        // C. Crypto-Beta Same-Side <= 9.0%: BTC Long (4.5% risk) + ETH Long (4.5% risk) = 9.0% => MSTR Long blocked, MSTR Short allowed!
        let pos_btc_45 = sample_pos("BTC-USDT-SWAP", Side::Long, 1.5, 100_000.0, 97_000.0, 1.5, 5); // $1,500 notional, ~$47 risk = 4.7%
        let pos_eth_45 = sample_pos("ETH-USDT-SWAP", Side::Long, 5.0, 3_000.0, 2_910.0, 5.0, 5);    // $1,500 notional, ~$47 risk = 4.7%
        let snap_beta = compute_portfolio_risk(&acct, &[pos_btc_45.clone(), pos_eth_45.clone()]);
        assert!(snap_beta.crypto_beta_long_pct >= 0.09);

        let p_mstr_long = solve_entry_sizing(
            mstr, Side::Long, &q_mstr, Some(400.0), 388.0, None, 0.0, 0.020, false, 5,
            &acct, &[pos_btc_45.clone(), pos_eth_45.clone()], &snap_beta,
        );
        assert!(!p_mstr_long.allowed);
        assert_eq!(p_mstr_long.block_code, "CRYPTO_BETA_CAP_EXCEEDED");

        let p_mstr_short = solve_entry_sizing(
            mstr, Side::Short, &q_mstr, Some(400.0), 412.0, None, 0.0, 0.020, false, 5,
            &acct, &[pos_btc_45, pos_eth_45], &snap_beta,
        );
        assert!(p_mstr_short.allowed, "Opposite-side MSTR Short must be allowed when Long beta is full");

        // D. Total Margin Utilization <= 70.0%: existing $680 margin on $1,000 equity caps new trade margin to <= $20 (total <= 70.0%)!
        let mut acct_mgn = sample_account();
        acct_mgn.used_margin_usd = 680.0;
        let snap_mgn = compute_portfolio_risk(&acct_mgn, &[]);
        let p_mgn_capped = solve_entry_sizing(
            nvda, Side::Long, &q_nvda, Some(140.0), 137.2, None, 0.0, 0.030, false, 5,
            &acct_mgn, &[], &snap_mgn,
        );
        assert!(p_mgn_capped.allowed);
        assert!(
            (680.0 + p_mgn_capped.margin_usd) / acct_mgn.total_eq_usd <= MAX_TOTAL_MARGIN_PCT,
            "Total margin utilization must never exceed 70.0%"
        );

        acct_mgn.used_margin_usd = 705.0;
        let snap_mgn_full = compute_portfolio_risk(&acct_mgn, &[]);
        let p_mgn_blocked = solve_entry_sizing(
            nvda, Side::Long, &q_nvda, Some(140.0), 137.2, None, 0.0, 0.020, false, 5,
            &acct_mgn, &[], &snap_mgn_full,
        );
        assert!(!p_mgn_blocked.allowed);
        assert_eq!(p_mgn_blocked.block_code, "MAX_TOTAL_MARGIN_EXCEEDED");

        let _ = q_btc;
        let _ = q_eth;
        let _ = eth;
        let _ = btc;
    }

    #[test]
    fn test_v10_section_2_3_all_5_circuit_breakers_and_partial_close_ban() {
        let spy = find_instrument("SPY-USDT-SWAP").unwrap();
        let q_spy = sample_quote("SPY-USDT-SWAP", 500.0, 2.0);

        // Scenario 1: DD = 8.5% (>= 8%) => risk capped at <= 2.0% (even for A+ requesting 4.5%), leverage capped at <= 3x!
        let mut acct_dd8 = sample_account();
        acct_dd8.twr_dd_pct = 8.5;
        let snap_dd8 = compute_portfolio_risk(&acct_dd8, &[]);
        let p_dd8 = solve_entry_sizing(
            spy, Side::Long, &q_spy, Some(500.0), 485.0, None, 0.0, 0.045, true, 5,
            &acct_dd8, &[], &snap_dd8,
        );
        assert!(p_dd8.allowed);
        assert!(p_dd8.risk_pct <= 0.020, "DD >= 8% must cap single-trade risk <= 2.0%");
        assert!(p_dd8.leverage <= 3, "DD >= 8% must cap leverage <= 3x");
        assert_eq!(p_dd8.leverage, 3);

        // Scenario 2: DD = 12.5% (>= 12%) => non-A+ blocked (`DD_12PCT_APLUS_ONLY`); A+ allowed with halved risk (<= 1.0%) and <= 3x leverage!
        let mut acct_dd12 = sample_account();
        acct_dd12.twr_dd_pct = 12.5;
        let snap_dd12 = compute_portfolio_risk(&acct_dd12, &[]);
        let p_dd12_routine = solve_entry_sizing(
            spy, Side::Long, &q_spy, Some(500.0), 485.0, None, 0.0, 0.025, false, 5,
            &acct_dd12, &[], &snap_dd12,
        );
        assert!(!p_dd12_routine.allowed);
        assert_eq!(p_dd12_routine.block_code, "DD_12PCT_APLUS_ONLY");

        let p_dd12_aplus = solve_entry_sizing(
            spy, Side::Long, &q_spy, Some(500.0), 485.0, None, 0.0, 0.040, true, 5,
            &acct_dd12, &[], &snap_dd12,
        );
        assert!(p_dd12_aplus.allowed);
        assert!(p_dd12_aplus.risk_pct <= 0.010, "DD >= 12% must halve risk to <= 1.0%");
        assert!(p_dd12_aplus.leverage <= 3);

        // Scenario 3: DD = 15.2% (>= 15%) => Close-only (`DD_15PCT_CLOSE_ONLY`), blocks even A+!
        let mut acct_dd15 = sample_account();
        acct_dd15.twr_dd_pct = 15.2;
        let snap_dd15 = compute_portfolio_risk(&acct_dd15, &[]);
        assert_eq!(snap_dd15.dd_risk_mult, 0.0);
        let p_dd15 = solve_entry_sizing(
            spy, Side::Long, &q_spy, Some(500.0), 485.0, None, 0.0, 0.035, true, 5,
            &acct_dd15, &[], &snap_dd15,
        );
        assert!(!p_dd15.allowed);
        assert_eq!(p_dd15.block_code, "DD_15PCT_CLOSE_ONLY");

        // Scenario 4: DD = 20.1% (>= 20%) OR dd20_flatten_paused => `DD_20PCT_FLATTEN_AND_PAUSE`, while exits remain fail-open!
        let mut acct_dd20 = sample_account();
        acct_dd20.twr_dd_pct = 20.1;
        let snap_dd20 = compute_portfolio_risk(&acct_dd20, &[]);
        assert_eq!(snap_dd20.dd_risk_mult, 0.0);
        let p_dd20 = solve_entry_sizing(
            spy, Side::Long, &q_spy, Some(500.0), 485.0, None, 0.0, 0.035, true, 5,
            &acct_dd20, &[], &snap_dd20,
        );
        assert!(!p_dd20.allowed);
        assert_eq!(p_dd20.block_code, "DD_20PCT_FLATTEN_AND_PAUSE");

        // Latched pause persists even if NAV recovers to 5% DD before manual confirmation!
        let mut acct_latched = sample_account();
        acct_latched.twr_dd_pct = 5.0;
        acct_latched.dd20_flatten_paused = true;
        let snap_latched = compute_portfolio_risk(&acct_latched, &[]);
        let p_latched = solve_entry_sizing(
            spy, Side::Long, &q_spy, Some(500.0), 485.0, None, 0.0, 0.025, true, 5,
            &acct_latched, &[], &snap_latched,
        );
        assert!(!p_latched.allowed);
        assert_eq!(p_latched.block_code, "DD_20PCT_FLATTEN_AND_PAUSE");

        // Scenario 5: 36h 2 consecutive stop-losses => `STOPLOSS_STREAK_36H_PAUSED`!
        let mut acct_sl2 = sample_account();
        acct_sl2.consecutive_sl_36h = 2;
        let snap_sl2 = compute_portfolio_risk(&acct_sl2, &[]);
        assert_eq!(snap_sl2.dd_risk_mult, 0.0);
        let p_sl2 = solve_entry_sizing(
            spy, Side::Long, &q_spy, Some(500.0), 485.0, None, 0.0, 0.025, true, 5,
            &acct_sl2, &[], &snap_sl2,
        );
        assert!(!p_sl2.allowed);
        assert_eq!(p_sl2.block_code, "STOPLOSS_STREAK_36H_PAUSED");

        // Fail-open risk-reducing actions during DD >= 20% + partial-close ban verification (Section 3.2)
        let open_pos = sample_pos("SPY-USDT-SWAP", Side::Long, 1.0, 500.0, 485.0, 1.0, 5);
        assert!(validate_risk_reducing_action("CLOSE", &acct_dd20, Some(&open_pos), None, Some(1.0)).is_ok());
        assert!(validate_risk_reducing_action("FULL_CLOSE", &acct_dd20, Some(&open_pos), None, None).is_ok());
        assert!(validate_risk_reducing_action("MOVE_SL", &acct_dd20, Some(&open_pos), Some(495.0), None).is_ok());
        assert!(validate_risk_reducing_action("MOVE_SL", &acct_dd20, Some(&open_pos), Some(480.0), None).is_err());

        // Partial position reductions MUST be rejected!
        assert!(validate_risk_reducing_action("PARTIAL_CLOSE", &acct_dd8, Some(&open_pos), None, Some(0.4)).is_err());
        assert!(validate_risk_reducing_action("REDUCE", &acct_dd8, Some(&open_pos), None, Some(0.5)).is_err());
        assert!(validate_risk_reducing_action("CLOSE", &acct_dd8, Some(&open_pos), None, Some(0.5)).is_err());

        // Kill switch blocks even FULL_CLOSE
        acct_dd20.kill_switch = true;
        assert!(validate_risk_reducing_action("CLOSE", &acct_dd20, Some(&open_pos), None, Some(1.0)).is_err());
    }

    #[test]
    fn test_v10_dd_headroom_prevents_simultaneous_sl_piercing_20pct_maxdd() {
        let spy = find_instrument("SPY-USDT-SWAP").unwrap();
        let nvda = find_instrument("NVDA-USDT-SWAP").unwrap();
        let q_nvda = sample_quote("NVDA-USDT-SWAP", 140.0, 2.0);

        // Current DD = 14.2% (A+ still eligible under <15% tier), existing SPY position already carries 5.0% open risk => 19.2% total!
        // Remaining headroom to 19.6% guard is only 0.4%, so a 1.0% A+ trade MUST be capped down to <= 0.4% risk!
        let mut acct = sample_account(); // $1,000 equity
        acct.twr_dd_pct = 14.2;
        let pos_spy = sample_pos("SPY-USDT-SWAP", Side::Long, 3.2, 500.0, 485.0, 3.2, 3); // ~$50 risk = 5.0%
        let snap = compute_portfolio_risk(&acct, &[pos_spy.clone()]);

        let plan = solve_entry_sizing(
            nvda, Side::Long, &q_nvda, Some(140.0), 135.8, None, 0.0, 0.040, true, 3,
            &acct, &[pos_spy], &snap,
        );
        assert!(plan.allowed);
        assert!(
            (acct.twr_dd_pct / 100.0) + snap.open_risk_pct + plan.risk_pct <= MAX_DD_HEADROOM_CEIL_PCT,
            "Current DD + total open risk must never exceed 19.6% MaxDD headroom ceiling"
        );
        let _ = spy;
    }

    #[test]
    fn test_v10_microstructure_slots_6_4_2_risk_clamps_and_short_liq_safety() {
        let acct = sample_account(); // $1,000 equity
        let snap = compute_portfolio_risk(&acct, &[]);
        let btc = find_instrument("BTC-USDT-SWAP").unwrap();

        // 1. Spread > 15 bps & slippage > 15 bps rejected
        let wide_q = sample_quote("BTC-USDT-SWAP", 100_000.0, 16.0);
        let p_spread = solve_entry_sizing(
            btc, Side::Long, &wide_q, None, 97_000.0, None, 0.0, 0.020, false, 5,
            &acct, &[], &snap,
        );
        assert!(!p_spread.allowed);
        assert_eq!(p_spread.block_code, "MAX_SPREAD_EXCEEDED");

        let tight_q = sample_quote("BTC-USDT-SWAP", 100_000.0, 2.0);
        let p_slip = solve_entry_sizing(
            btc, Side::Long, &tight_q, Some(100_200.0), 97_000.0, None, 0.0, 0.020, false, 5,
            &acct, &[], &snap,
        );
        assert!(!p_slip.allowed);
        assert_eq!(p_slip.block_code, "MAX_SLIPPAGE_EXCEEDED");

        // 2. Routine risk clamped <= 3.0%, A+ clamped <= 4.5%, default 2.0% when risk_pct_cap == 0.0 (with target_margin_usd > 0)
        let p_routine_clamp = solve_entry_sizing(
            btc, Side::Long, &tight_q, Some(100_000.0), 97_000.0, None, 0.0, 0.060, false, 5,
            &acct, &[], &snap,
        );
        assert!(p_routine_clamp.allowed);
        assert!(p_routine_clamp.risk_pct <= PERP_ROUTINE_CAP_PCT);
        assert!(p_routine_clamp.risk_pct > 0.028);

        let p_aplus_clamp = solve_entry_sizing(
            btc, Side::Short, &tight_q, Some(100_000.0), 103_000.0, None, 0.0, 0.080, true, 5,
            &acct, &[], &snap,
        );
        assert!(p_aplus_clamp.allowed);
        assert!(p_aplus_clamp.risk_pct <= PERP_APLUS_CAP_PCT);
        assert!(p_aplus_clamp.risk_pct > 0.042);
        assert!(p_aplus_clamp.liq_safety_ratio >= MIN_LIQ_SAFETY_RATIO);

        let p_default_2pct = solve_entry_sizing(
            btc, Side::Long, &tight_q, Some(100_000.0), 97_000.0, None, 95.0, 0.0, false, 5,
            &acct, &[], &snap,
        );
        assert!(p_default_2pct.allowed);
        assert!(p_default_2pct.risk_pct <= PERP_DEFAULT_RISK_PCT);

        // 3. Metals <= 2, US Equity <= 4, Total <= 6, Total Open Risk <= 12.0%
        let pos_us_4 = vec![
            sample_pos("NVDA-USDT-SWAP", Side::Long, 0.5, 140.0, 141.0, 0.5, 5),
            sample_pos("AAPL-USDT-SWAP", Side::Long, 0.5, 220.0, 221.0, 0.5, 5),
            sample_pos("MSFT-USDT-SWAP", Side::Long, 0.2, 420.0, 422.0, 0.2, 5),
            sample_pos("GOOGL-USDT-SWAP", Side::Long, 0.5, 180.0, 181.0, 0.5, 5),
        ];
        let snap_4us = compute_portfolio_risk(&acct, &pos_us_4);
        let amd = find_instrument("AMD-USDT-SWAP").unwrap();
        let q_amd = sample_quote("AMD-USDT-SWAP", 160.0, 2.0);
        let p_5th_us = solve_entry_sizing(
            amd, Side::Long, &q_amd, Some(160.0), 155.0, None, 0.0, 0.020, false, 5,
            &acct, &pos_us_4, &snap_4us,
        );
        assert!(!p_5th_us.allowed);
        assert_eq!(p_5th_us.block_code, "MAX_US_EQUITY_SLOTS_REACHED");

        let mut pos_6 = pos_us_4;
        pos_6.push(sample_pos("XAU-USDT-SWAP", Side::Long, 10.0, 2_650.0, 2_660.0, 10.0, 5));
        pos_6.push(sample_pos("XAG-USDT-SWAP", Side::Long, 100.0, 30.0, 30.5, 100.0, 5));
        let snap_6 = compute_portfolio_risk(&acct, &pos_6);
        let p_7th = solve_entry_sizing(
            btc, Side::Long, &tight_q, Some(100_000.0), 97_000.0, None, 0.0, 0.020, false, 5,
            &acct, &pos_6, &snap_6,
        );
        assert!(!p_7th.allowed);
        assert_eq!(p_7th.block_code, "MAX_TOTAL_SLOTS_REACHED");

        // Total open risk >= 12.0% blocked
        let pos_12pct = vec![
            sample_pos("NVDA-USDT-SWAP", Side::Long, 10.0, 140.0, 133.5, 10.0, 5), // ~$67 risk = 6.7%
            sample_pos("XAU-USDT-SWAP", Side::Long, 400.0, 2_650.0, 2_515.0, 400.0, 5), // ~$55 risk = 5.5% => 12.2%
        ];
        let snap_12pct = compute_portfolio_risk(&acct, &pos_12pct);
        assert!(snap_12pct.open_risk_pct >= MAX_TOTAL_OPEN_RISK_PCT);
        let p_over_12 = solve_entry_sizing(
            btc, Side::Long, &tight_q, Some(100_000.0), 97_000.0, None, 0.0, 0.020, false, 5,
            &acct, &pos_12pct, &snap_12pct,
        );
        assert!(!p_over_12.allowed);
        assert_eq!(p_over_12.block_code, "MAX_TOTAL_OPEN_RISK_EXCEEDED");
    }

    #[test]
    fn test_redteam_134_move_sl_repair_sl_guards_and_inferred_margin_when_lev_omitted() {
        let acct = sample_account();

        // 1. Wide-stop position (8% stop: $500 -> $460) with leverage=0 and margin_usd=0 MUST infer <=2x leverage ($250 margin, NOT $100 @ 5x!)
        let mut wide_pos_no_lev = sample_pos("SPY-USDT-SWAP", Side::Long, 1.0, 500.0, 460.0, 1.0, 2);
        wide_pos_no_lev.leverage = 0;
        wide_pos_no_lev.margin_usd = 0.0;
        let snap_inferred = compute_portfolio_risk(&acct, &[wide_pos_no_lev]);
        assert!(
            (snap_inferred.used_margin_usd - 250.0).abs() < 1e-6,
            "8% stop with omitted leverage must infer 2x margin ($250), got ${:.2}",
            snap_inferred.used_margin_usd
        );

        // 2. MOVE_SL & REPAIR_SL reject target_sl on wrong/already-triggered side of mark_px
        let pos_live = sample_pos("SPY-USDT-SWAP", Side::Long, 1.0, 500.0, 485.0, 1.0, 5);
        assert!(
            validate_risk_reducing_action("MOVE_SL", &acct, Some(&pos_live), Some(500.0), None).is_err(),
            "MOVE_SL at/above mark_px on Long must fail"
        );
        assert!(
            validate_risk_reducing_action("REPAIR_SL", &acct, Some(&pos_live), Some(501.0), None).is_err(),
            "REPAIR_SL above mark_px on Long must fail"
        );

        // 3. MOVE_SL when current_sl_px == 0 rejects arbitrarily wide stop (-50% / >20% margin loss)
        let mut pos_no_sl = sample_pos("SPY-USDT-SWAP", Side::Long, 1.0, 500.0, 0.0, 0.0, 5);
        pos_no_sl.initial_risk_dist_px = 0.0;
        assert!(
            validate_risk_reducing_action("MOVE_SL", &acct, Some(&pos_no_sl), Some(250.0), None).is_err(),
            "MOVE_SL with current_sl_px=0 must reject -50% stop violating 20% margin loss & liq safety"
        );
        assert!(
            validate_risk_reducing_action("MOVE_SL", &acct, Some(&pos_no_sl), Some(490.0), None).is_ok(),
            "MOVE_SL with current_sl_px=0 and compliant 2% stop must succeed"
        );

        // 4. REPAIR_SL remains fail-open on gapped mark (mark=475 < initial SL 485, placing emergency SL at 470 > liq_px ~403),
        //    but rejects target_sl placed beyond isolated liq_px (e.g. 380 < 403)!
        let mut pos_gapped = sample_pos("SPY-USDT-SWAP", Side::Long, 1.0, 500.0, 0.0, 0.0, 5);
        pos_gapped.mark_px = 475.0;
        assert!(
            validate_risk_reducing_action("REPAIR_SL", &acct, Some(&pos_gapped), Some(470.0), None).is_ok(),
            "REPAIR_SL must stay fail-open for gapped solvent mark"
        );
        assert!(
            validate_risk_reducing_action("REPAIR_SL", &acct, Some(&pos_gapped), Some(380.0), None).is_err(),
            "REPAIR_SL past isolated liquidation price must be rejected"
        );
    }
}
