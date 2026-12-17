// 📡 free trading signals — daily picks: https://194-242-56-10.sslip.io/m/gh
//! Dual-timescale Regime Sensor (`P04`), DST-aware US Eastern Session Clock (`P15`),
//! Discounted Online Bandit + Tabular Directional CUSUM (`P03`, `P05`), and
//! V10 3-Archetype (`BREAKOUT` / `CONTINUATION` / `REVERSAL`) Symmetrical 24-Asset
//! Candidate Ranker with A+ Conviction & Explicit Non-Entry Reasons (`skip_reason`).

use crate::risk::PortfolioRiskSnapshot;
use crate::types::{
    AccountState, AlphaOutput, AssetGroup, BanditCusumState, ClusterId, EntryCandidate,
    ExitProfile, Genome, InstrumentSpec, IntelSnapshot, LiveQuote, OpenPosition, Side,
    ACTIVE_SWAPS, MAX_STANDARD_LEVERAGE, NUM_ACTIVE_SWAPS, NUM_ALPHAS, PERP_APLUS_CAP_PCT,
    PERP_DEFAULT_RISK_PCT, PERP_ROUTINE_CAP_PCT,
};

const CLUSTER_ORDER: [ClusterId; 6] = [
    ClusterId::CryptoMajor,
    ClusterId::CryptoEquity,
    ClusterId::AiSemi,
    ClusterId::MegaTech,
    ClusterId::UsIndex,
    ClusterId::Metals,
];

const BANDIT_GAMMA: f64 = 0.90;
const BANDIT_BETA: f64 = 2.2;
const BANDIT_EMPIRICAL_MIX: f64 = 0.75;
const BANDIT_PRIOR_MIX: f64 = 0.25;
const BANDIT_MIN_WEIGHT: f64 = 0.06;
const BANDIT_MAX_WEIGHT: f64 = 0.58;

const CUSUM_SLACK_R: f64 = 0.08;
const CUSUM_TRIGGER: f64 = 1.45;
const CUSUM_RECOVER: f64 = 0.95;
const CUSUM_RISK_SCALE: f64 = 0.42;
const CUSUM_READINESS_PENALTY: f64 = 10.5;

const PRIOR_WEIGHT_REF: [f64; NUM_ALPHAS] = [0.22, 0.22, 0.20, 0.22, 0.14];

#[derive(Debug, Clone)]
pub struct RegimeSummary {
    pub global_regime: String,
    pub cluster_regimes: [(ClusterId, String); 6],
    pub session_us: String, // "REGULAR_ACTIVE" | "EXTENDED_ACTIVE" | "PRE_CLOSE_WINDOW" | "FRIDAY_PRE_CLOSE" | "WEEKEND_CLOSED" | "MACRO_BLACKOUT"
    pub allow_us_entry: bool,
    pub is_us_pre_close: bool,
    pub is_friday_pre_close: bool,
    pub breadth_up_pct: f64,
    pub breadth_down_pct: f64,
}

impl Default for RegimeSummary {
    fn default() -> Self {
        Self {
            global_regime: "CHOP_MEAN_REVERT".to_string(),
            cluster_regimes: [
                (ClusterId::CryptoMajor, "CHOP_MEAN_REVERT".to_string()),
                (ClusterId::CryptoEquity, "CHOP_MEAN_REVERT".to_string()),
                (ClusterId::AiSemi, "CHOP_MEAN_REVERT".to_string()),
                (ClusterId::MegaTech, "CHOP_MEAN_REVERT".to_string()),
                (ClusterId::UsIndex, "CHOP_MEAN_REVERT".to_string()),
                (ClusterId::Metals, "CHOP_MEAN_REVERT".to_string()),
            ],
            session_us: "REGULAR_ACTIVE".to_string(),
            allow_us_entry: true,
            is_us_pre_close: false,
            is_friday_pre_close: false,
            breadth_up_pct: 0.0,
            breadth_down_pct: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SessionClock {
    session_us: &'static str,
    allow_us_entry: bool,
    is_us_pre_close: bool,
    is_friday_pre_close: bool,
    is_weekend: bool,
}

/// Proleptic Gregorian civil date `(year, month 1..=12, day 1..=31)` from days since `1970-01-01`.
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

/// Days since `1970-01-01` from proleptic Gregorian `(year, month 1..=12, day 1..=31)`.
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = (y as i64) - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Returns `true` if `utc_sec` falls inside US Eastern Daylight Time (`EDT = UTC-4`, 2nd Sun Mar 07:00 UTC .. 1st Sun Nov 06:00 UTC).
fn is_us_eastern_dst(utc_sec: i64) -> bool {
    let utc_days = utc_sec.div_euclid(86_400);
    let (year, _, _) = civil_from_days(utc_days);

    // Second Sunday in March at 02:00 EST = 07:00 UTC
    let mar1 = days_from_civil(year, 3, 1);
    let mar1_wday = (mar1 + 4).rem_euclid(7); // 0 = Sun .. 6 = Sat
    let first_sun_mar = mar1 + (7 - mar1_wday) % 7;
    let second_sun_mar = first_sun_mar + 7;
    let dst_start_sec = second_sun_mar * 86_400 + 7 * 3600;

    // First Sunday in November at 02:00 EDT = 06:00 UTC
    let nov1 = days_from_civil(year, 11, 1);
    let nov1_wday = (nov1 + 4).rem_euclid(7);
    let first_sun_nov = nov1 + (7 - nov1_wday) % 7;
    let dst_end_sec = first_sun_nov * 86_400 + 6 * 3600;

    utc_sec >= dst_start_sec && utc_sec < dst_end_sec
}

fn evaluate_us_session(
    now_ms: i64,
    allow_extended_hours_us: bool,
    intel: &IntelSnapshot,
    intel_causal: bool,
) -> SessionClock {
    let utc_sec = now_ms.div_euclid(1000);
    let utc_days = utc_sec.div_euclid(86_400);
    let utc_sec_of_day = utc_sec.rem_euclid(86_400) as u32;
    let utc_wday = (utc_days + 4).rem_euclid(7) as u8; // 0 = Sun, 1 = Mon .. 5 = Fri, 6 = Sat
    let utc_min_of_day = (utc_sec_of_day / 60) as u32;

    let ny_offset_sec = if is_us_eastern_dst(utc_sec) {
        -4 * 3600
    } else {
        -5 * 3600
    };
    let ny_sec = utc_sec + ny_offset_sec;
    let ny_days = ny_sec.div_euclid(86_400);
    let ny_sec_of_day = ny_sec.rem_euclid(86_400) as u32;
    let ny_wday = (ny_days + 4).rem_euclid(7) as u8; // 0 = Sun .. 6 = Sat
    let ny_min_of_day = (ny_sec_of_day / 60) as u32;

    // Weekend closure: Sat >= 00:00 UTC through Sun < 23:00 UTC, or NY Fri >= 20:00 ET to Sun < 18:00 ET.
    let is_utc_weekend = utc_wday == 6 || (utc_wday == 0 && utc_min_of_day < 23 * 60);
    let is_ny_weekend = (ny_wday == 5 && ny_min_of_day >= 20 * 60)
        || ny_wday == 6
        || (ny_wday == 0 && ny_min_of_day < 18 * 60);
    let is_weekend = is_utc_weekend || is_ny_weekend;

    // NY 15:30..16:00 ET pre-close window (930..960 minutes from midnight ET).
    let is_us_pre_close =
        !is_weekend && (1..=5).contains(&ny_wday) && (930..960).contains(&ny_min_of_day);
    let is_friday_pre_close = is_us_pre_close && ny_wday == 5;

    // Active Tier-3 macro blackout: [-15, +20] min around release when title is non-empty & causally aligned.
    let is_macro_blackout = intel_causal
        && !intel.next_macro_title.trim().is_empty()
        && (-15..=20).contains(&intel.next_macro_blackout_in_min);

    let (session_us, allow_us_entry) = if is_weekend {
        ("WEEKEND_CLOSED", false)
    } else if is_macro_blackout {
        ("MACRO_BLACKOUT", false)
    } else if is_friday_pre_close {
        ("FRIDAY_PRE_CLOSE", false)
    } else if is_us_pre_close {
        ("PRE_CLOSE_WINDOW", true)
    } else if (1..=5).contains(&ny_wday) && (570..960).contains(&ny_min_of_day) {
        // NY 09:30..16:00 ET Mon-Fri
        ("REGULAR_ACTIVE", true)
    } else {
        // Pre-market, after-hours, and overnight sessions cleanly enabled when allow_extended_hours_us = true!
        ("EXTENDED_ACTIVE", allow_extended_hours_us)
    };

    SessionClock {
        session_us,
        allow_us_entry,
        is_us_pre_close,
        is_friday_pre_close,
        is_weekend,
    }
}

#[inline]
fn is_intel_timestamp_causal(intel: &IntelSnapshot, ref_ts_ms: i64) -> bool {
    if ref_ts_ms > 0 && intel.generated_at_ms > 0 {
        let delta = ref_ts_ms - intel.generated_at_ms;
        if delta < -300_000 || delta > 86_400_000 {
            return false;
        }
    }
    true
}

fn cluster_velocity_thresholds(cluster: ClusterId) -> (f64, f64, f64, f64, f64, f64, f64) {
    // Returns (up_1h, up_4h, up_24h, down_4h, down_24h, panic_4h, panic_24h) in percentage points.
    match cluster {
        ClusterId::CryptoMajor | ClusterId::CryptoEquity => {
            (1.20, 2.00, 3.50, -1.80, -3.20, -2.80, -5.00)
        }
        ClusterId::AiSemi | ClusterId::MegaTech => {
            (0.90, 1.50, 2.80, -1.40, -2.60, -2.20, -4.20)
        }
        ClusterId::UsIndex | ClusterId::Metals => {
            (0.60, 0.95, 1.75, -0.95, -1.75, -1.50, -2.80)
        }
    }
}

fn classify_cluster_regime(
    cluster: ClusterId,
    alphas: &[AlphaOutput; NUM_ACTIVE_SWAPS],
    intel: &IntelSnapshot,
    intel_causal: bool,
) -> &'static str {
    let mut n = 0usize;
    let mut sum_1h = 0.0;
    let mut sum_4h = 0.0;
    let mut sum_24h = 0.0;
    let mut sum_er = 0.0;
    let mut sum_sq = 0.0;
    let mut max_abs_4h = 0.0_f64;
    let mut vals_4h = [0.0_f64; NUM_ACTIVE_SWAPS];
    let mut vals_24h = [0.0_f64; NUM_ACTIVE_SWAPS];

    for (i, spec) in ACTIVE_SWAPS.iter().enumerate() {
        if spec.cluster == cluster {
            let a = &alphas[i];
            let c1 = if a.chg_1h_pct.is_finite() { a.chg_1h_pct } else { 0.0 };
            let c4 = if a.chg_4h_pct.is_finite() { a.chg_4h_pct } else { 0.0 };
            let c24 = if a.chg_24h_pct.is_finite() { a.chg_24h_pct } else { 0.0 };
            let er = if a.er_4h.is_finite() { a.er_4h.clamp(0.0, 1.0) } else { 0.0 };
            let sq = if a.scores[2].is_finite() { a.scores[2] } else { 0.0 };

            sum_1h += c1;
            sum_4h += c4;
            sum_24h += c24;
            sum_er += er;
            sum_sq += sq;
            max_abs_4h = max_abs_4h.max(c4.abs());
            vals_4h[n] = c4;
            vals_24h[n] = c24;
            n += 1;
        }
    }

    if n == 0 {
        return "CHOP_MEAN_REVERT";
    }

    let nf = n as f64;
    let avg_1h = sum_1h / nf;
    let avg_4h = sum_4h / nf;
    let avg_24h = sum_24h / nf;
    let avg_er = sum_er / nf;
    let avg_sq = sum_sq / nf;

    let mut var_4h = 0.0;
    let mut var_24h = 0.0;
    for k in 0..n {
        let d4 = vals_4h[k] - avg_4h;
        let d24 = vals_24h[k] - avg_24h;
        var_4h += d4 * d4;
        var_24h += d24 * d24;
    }
    let disp_4h = (var_4h / nf).sqrt();
    let disp_24h = (var_24h / nf).sqrt();

    let (up_1h, up_4h, up_24h, down_4h, down_24h, panic_4h, panic_24h) =
        cluster_velocity_thresholds(cluster);
    let is_crypto = matches!(cluster, ClusterId::CryptoMajor | ClusterId::CryptoEquity);
    let fg = if intel_causal && intel.fear_greed > 0.0 {
        intel.fear_greed
    } else {
        50.0
    };

    // 1. Acute downside flush / waterfall
    let is_panic = avg_4h <= panic_4h
        || avg_1h <= -up_1h * 1.40
        || (avg_24h <= panic_24h && avg_1h <= -0.25)
        || (is_crypto && fg <= 22.0 && avg_4h <= down_4h);
    if is_panic {
        return "PANIC_FLUSH";
    }

    // 2. Fast upward impulse / squeeze or sustained trend expansion up
    let strong_up_velocity = avg_4h >= up_4h
        || (avg_24h >= up_24h && avg_4h > -0.60 * up_4h && avg_1h > -0.80 * up_1h)
        || (avg_1h >= up_1h && avg_4h >= 0.35 * up_4h)
        || (avg_er >= 0.42 && avg_4h >= 0.55 * up_4h && avg_24h >= 0.55 * up_24h);

    if strong_up_velocity {
        let squeeze_signature = avg_sq >= 3.5
            || (is_crypto && fg <= 35.0)
            || (avg_1h >= up_1h && avg_er < 0.45)
            || (avg_4h >= up_4h && avg_er < 0.38);
        return if squeeze_signature {
            "SQUEEZE_EXPANSION_UP"
        } else {
            "TREND_EXPANSION_UP"
        };
    }

    // 3. Sustained downward trend expansion
    let strong_down_velocity = avg_4h <= down_4h
        || (avg_24h <= down_24h && avg_4h < 0.50 * up_4h)
        || (avg_er >= 0.42 && avg_4h <= 0.55 * down_4h && avg_24h <= 0.55 * down_24h);
    if strong_down_velocity {
        return "TREND_EXPANSION_DOWN";
    }

    // 4. High cross-sectional dispersion / leader-laggard rotation
    let is_rotating = disp_4h >= 0.70 * up_4h
        || disp_24h >= 0.80 * up_24h
        || (avg_er >= 0.38 && max_abs_4h >= 0.85 * up_4h);
    if is_rotating {
        return "MOMENTUM_ROTATION";
    }

    // 5. Default low-efficiency range / mean reversion
    "CHOP_MEAN_REVERT"
}

pub fn detect_regime_and_session(
    now_ms: i64,
    allow_extended_hours_us: bool,
    alphas: &[AlphaOutput; 24],
    intel: &IntelSnapshot,
) -> RegimeSummary {
    let intel_causal = is_intel_timestamp_causal(intel, now_ms);
    let clock = evaluate_us_session(now_ms, allow_extended_hours_us, intel, intel_causal);

    let mut up_count = 0usize;
    let mut down_count = 0usize;
    for a in alphas.iter() {
        let c1 = if a.chg_1h_pct.is_finite() { a.chg_1h_pct } else { 0.0 };
        let c4 = if a.chg_4h_pct.is_finite() { a.chg_4h_pct } else { 0.0 };
        let c24 = if a.chg_24h_pct.is_finite() { a.chg_24h_pct } else { 0.0 };
        let pulse = 0.55 * c4 + 0.25 * c1 + 0.20 * (c24 / 3.0);

        if pulse >= 0.15 || (c4 >= 0.20 && c24 >= 0.0) || (c24 >= 0.60 && c4 >= -0.10) {
            up_count += 1;
        } else if pulse <= -0.15 || (c4 <= -0.20 && c24 <= 0.0) || (c24 <= -0.60 && c4 <= 0.10) {
            down_count += 1;
        }
    }
    let breadth_up_pct = (up_count as f64 / NUM_ACTIVE_SWAPS as f64) * 100.0;
    let breadth_down_pct = (down_count as f64 / NUM_ACTIVE_SWAPS as f64) * 100.0;

    let mut cluster_labels = ["CHOP_MEAN_REVERT"; 6];
    for (idx, &cid) in CLUSTER_ORDER.iter().enumerate() {
        cluster_labels[idx] = classify_cluster_regime(cid, alphas, intel, intel_causal);
    }

    let global_label: &'static str = if clock.is_weekend {
        if cluster_labels[0] != "CHOP_MEAN_REVERT" {
            cluster_labels[0]
        } else {
            cluster_labels
                .iter()
                .copied()
                .find(|&r| r != "CHOP_MEAN_REVERT")
                .unwrap_or("CHOP_MEAN_REVERT")
        }
    } else {
        let mut squeeze_up = 0usize;
        let mut trend_up = 0usize;
        let mut trend_down = 0usize;
        let mut panic = 0usize;
        let mut rotation = 0usize;

        for &lbl in &cluster_labels {
            match lbl {
                "SQUEEZE_EXPANSION_UP" => squeeze_up += 1,
                "TREND_EXPANSION_UP" => trend_up += 1,
                "TREND_EXPANSION_DOWN" => trend_down += 1,
                "PANIC_FLUSH" => panic += 1,
                "MOMENTUM_ROTATION" => rotation += 1,
                _ => {}
            }
        }

        let up_total = squeeze_up + trend_up;
        let down_total = panic + trend_down;
        let fg = if intel_causal && intel.fear_greed > 0.0 {
            intel.fear_greed
        } else {
            50.0
        };

        if panic >= 2 || (panic >= 1 && (breadth_down_pct >= 55.0 || fg <= 20.0)) {
            "PANIC_FLUSH"
        } else if squeeze_up >= 2
            || (squeeze_up >= 1 && down_total == 0 && (breadth_up_pct >= 45.0 || breadth_down_pct < 20.0))
        {
            "SQUEEZE_EXPANSION_UP"
        } else if up_total >= 2 && down_total == 0 && breadth_up_pct >= 45.0 {
            if squeeze_up > 0 {
                "SQUEEZE_EXPANSION_UP"
            } else {
                "TREND_EXPANSION_UP"
            }
        } else if down_total >= 2 && up_total == 0 && breadth_down_pct >= 45.0 {
            if panic > 0 {
                "PANIC_FLUSH"
            } else {
                "TREND_EXPANSION_DOWN"
            }
        } else if up_total == 1 && down_total == 0 && rotation == 0 && breadth_down_pct < 15.0 {
            if squeeze_up == 1 {
                "SQUEEZE_EXPANSION_UP"
            } else {
                "MOMENTUM_ROTATION"
            }
        } else if down_total == 1 && up_total == 0 && rotation == 0 && breadth_up_pct < 15.0 {
            if panic == 1 {
                "PANIC_FLUSH"
            } else {
                "TREND_EXPANSION_DOWN"
            }
        } else if up_total + down_total + rotation >= 1
            || (breadth_up_pct >= 25.0 && breadth_down_pct >= 25.0)
        {
            "MOMENTUM_ROTATION"
        } else {
            "CHOP_MEAN_REVERT"
        }
    };

    let cluster_regimes = [
        (CLUSTER_ORDER[0], cluster_labels[0].to_string()),
        (CLUSTER_ORDER[1], cluster_labels[1].to_string()),
        (CLUSTER_ORDER[2], cluster_labels[2].to_string()),
        (CLUSTER_ORDER[3], cluster_labels[3].to_string()),
        (CLUSTER_ORDER[4], cluster_labels[4].to_string()),
        (CLUSTER_ORDER[5], cluster_labels[5].to_string()),
    ];

    RegimeSummary {
        global_regime: global_label.to_string(),
        cluster_regimes,
        session_us: clock.session_us.to_string(),
        allow_us_entry: clock.allow_us_entry,
        is_us_pre_close: clock.is_us_pre_close,
        is_friday_pre_close: clock.is_friday_pre_close,
        breadth_up_pct,
        breadth_down_pct,
    }
}

fn sanitize_and_normalize_5(
    weights: &[f64; NUM_ALPHAS],
    fallback: &[f64; NUM_ALPHAS],
) -> [f64; NUM_ALPHAS] {
    let mut out = [0.0; NUM_ALPHAS];
    let mut sum = 0.0;
    for i in 0..NUM_ALPHAS {
        let v = if weights[i].is_finite() && weights[i] > 0.0 {
            weights[i]
        } else {
            0.0
        };
        out[i] = v;
        sum += v;
    }
    if sum <= 1e-12 {
        let mut fsum = 0.0;
        for i in 0..NUM_ALPHAS {
            let v = if fallback[i].is_finite() && fallback[i] > 0.0 {
                fallback[i]
            } else {
                1.0 / NUM_ALPHAS as f64
            };
            out[i] = v;
            fsum += v;
        }
        for v in &mut out {
            *v /= fsum;
        }
    } else {
        for v in &mut out {
            *v /= sum;
        }
    }
    out
}

/// Projects positive weights onto `{ w in [min_w, max_w]^5 : sum(w) == 1.0 }` via water-filling redistribution.
fn clamp_and_normalize_simplex(
    raw: &[f64; NUM_ALPHAS],
    min_w: f64,
    max_w: f64,
) -> [f64; NUM_ALPHAS] {
    let default_w = [0.24, 0.24, 0.20, 0.20, 0.12];
    let mut w = sanitize_and_normalize_5(raw, &default_w);
    let mut fixed = [false; NUM_ALPHAS];

    for _ in 0..NUM_ALPHAS {
        let mut fixed_sum = 0.0;
        let mut free_sum = 0.0;
        let mut free_count = 0usize;
        for i in 0..NUM_ALPHAS {
            if fixed[i] {
                fixed_sum += w[i];
            } else {
                free_sum += w[i];
                free_count += 1;
            }
        }
        if free_count == 0 {
            break;
        }
        let rem = (1.0 - fixed_sum).max(0.0);
        for i in 0..NUM_ALPHAS {
            if !fixed[i] {
                w[i] = if free_sum > 1e-12 {
                    w[i] * (rem / free_sum)
                } else {
                    rem / (free_count as f64)
                };
            }
        }

        let mut changed = false;
        for i in 0..NUM_ALPHAS {
            if !fixed[i] {
                if w[i] < min_w {
                    w[i] = min_w;
                    fixed[i] = true;
                    changed = true;
                } else if w[i] > max_w {
                    w[i] = max_w;
                    fixed[i] = true;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    let total: f64 = w.iter().sum();
    let diff = 1.0 - total;
    if diff.abs() > 1e-15 {
        for item in &mut w {
            let candidate = *item + diff;
            if (min_w..=max_w).contains(&candidate) {
                *item = candidate;
                break;
            }
        }
    }
    w
}

pub fn update_bandit_and_cusum(
    state: &mut BanditCusumState,
    alpha_idx: usize,
    side_is_short: bool,
    realized_r: f64,
    prior_weights: &[f64; 5],
) {
    if !realized_r.is_finite() {
        return;
    }
    let r = realized_r.clamp(-6.0, 10.0);
    let default_prior = [0.24, 0.24, 0.20, 0.20, 0.12];
    let prior = sanitize_and_normalize_5(prior_weights, &default_prior);

    state.total_trades_observed = state.total_trades_observed.saturating_add(1);

    if alpha_idx < NUM_ALPHAS {
        state.alpha_counts[alpha_idx] = state.alpha_counts[alpha_idx].saturating_add(1);
        let prev = if state.alpha_ewma_r[alpha_idx].is_finite() {
            state.alpha_ewma_r[alpha_idx]
        } else {
            0.0
        };
        state.alpha_ewma_r[alpha_idx] = BANDIT_GAMMA * prev + (1.0 - BANDIT_GAMMA) * r;
    }

    let mut max_logit = f64::NEG_INFINITY;
    let mut logits = [0.0; NUM_ALPHAS];
    for i in 0..NUM_ALPHAS {
        let ewma = if state.alpha_ewma_r[i].is_finite() {
            state.alpha_ewma_r[i]
        } else {
            0.0
        };
        let l = (BANDIT_BETA * ewma).clamp(-30.0, 30.0);
        logits[i] = l;
        if l > max_logit {
            max_logit = l;
        }
    }

    let mut exp_vals = [0.0; NUM_ALPHAS];
    let mut exp_sum = 0.0;
    for i in 0..NUM_ALPHAS {
        let e = (logits[i] - max_logit).exp();
        exp_vals[i] = e;
        exp_sum += e;
    }

    let mut blended = [0.0; NUM_ALPHAS];
    for i in 0..NUM_ALPHAS {
        let emp = if exp_sum > 0.0 {
            exp_vals[i] / exp_sum
        } else {
            1.0 / NUM_ALPHAS as f64
        };
        blended[i] = BANDIT_EMPIRICAL_MIX * emp + BANDIT_PRIOR_MIX * prior[i];
    }

    state.effective_weights =
        clamp_and_normalize_simplex(&blended, BANDIT_MIN_WEIGHT, BANDIT_MAX_WEIGHT);

    if side_is_short {
        let prev_s = if state.short_cusum_neg.is_finite() {
            state.short_cusum_neg.max(0.0)
        } else {
            0.0
        };
        state.short_cusum_neg = (prev_s - (r + CUSUM_SLACK_R)).max(0.0);
        if state.short_cusum_neg >= CUSUM_TRIGGER {
            state.short_drift_alert = true;
        } else if state.short_cusum_neg < CUSUM_RECOVER {
            state.short_drift_alert = false;
        }
        // Gentle cross-decay so opposite direction cannot stay latched forever without observations
        if state.long_cusum_neg.is_finite() && state.long_cusum_neg > 0.0 {
            state.long_cusum_neg *= 0.94;
            if state.long_cusum_neg < CUSUM_RECOVER {
                state.long_drift_alert = false;
            }
        }
    } else {
        let prev_l = if state.long_cusum_neg.is_finite() {
            state.long_cusum_neg.max(0.0)
        } else {
            0.0
        };
        state.long_cusum_neg = (prev_l - (r + CUSUM_SLACK_R)).max(0.0);
        if state.long_cusum_neg >= CUSUM_TRIGGER {
            state.long_drift_alert = true;
        } else if state.long_cusum_neg < CUSUM_RECOVER {
            state.long_drift_alert = false;
        }
        if state.short_cusum_neg.is_finite() && state.short_cusum_neg > 0.0 {
            state.short_cusum_neg *= 0.94;
            if state.short_cusum_neg < CUSUM_RECOVER {
                state.short_drift_alert = false;
            }
        }
    }
}

fn lookup_cluster_regime<'a>(regime: &'a RegimeSummary, cluster: ClusterId) -> &'a str {
    for (cid, label) in &regime.cluster_regimes {
        if *cid == cluster {
            return label.as_str();
        }
    }
    regime.global_regime.as_str()
}

fn regime_alpha_tilt(regime_label: &str) -> [f64; NUM_ALPHAS] {
    // [0]=INTRADAY_MOMENTUM, [1]=PULLBACK_RECLAIM, [2]=SQUEEZE_IGNITION, [3]=TREND_CORE, [4]=CLUSTER_RV (REVERSAL)
    // Symmetrical across up/down expansions; supports both breakdown momentum and confirmed post-flush reversals in PANIC_FLUSH!
    match regime_label {
        "SQUEEZE_EXPANSION_UP" => [1.18, 0.95, 1.32, 1.05, 0.72],
        "TREND_EXPANSION_UP" | "TREND_EXPANSION_DOWN" => [1.15, 1.22, 0.95, 1.28, 0.75],
        "MOMENTUM_ROTATION" => [1.22, 1.15, 1.05, 1.10, 0.85],
        "PANIC_FLUSH" => [0.68, 0.88, 1.28, 0.95, 1.38],
        "CHOP_MEAN_REVERT" => [0.78, 1.05, 1.12, 0.82, 1.35],
        _ => [1.0, 1.0, 1.0, 1.0, 1.0],
    }
}

fn check_hard_flow_or_session_veto(
    spec: &InstrumentSpec,
    side: Side,
    intel: &IntelSnapshot,
    intel_causal: bool,
    regime: &RegimeSummary,
    genome: &Genome,
) -> Option<&'static str> {
    // 1. Extreme Fear + Smart Money short squeeze safety guard (P06 defensive protection, strictly causal)
    if intel_causal && side == Side::Short {
        let btc_sm = intel.assets[0].smart_money_long_pct;
        let own_sm = match spec.idx {
            0 => intel.assets[0].smart_money_long_pct,
            1 => intel.assets[1].smart_money_long_pct,
            2 => intel.assets[2].smart_money_long_pct,
            3 => intel.assets[3].smart_money_long_pct,
            _ => -1.0,
        };

        let is_extreme_fear =
            intel.fear_greed > 0.0 && intel.fear_greed <= genome.extreme_fear_max;
        let is_fear_zone = intel.fear_greed > 0.0
            && intel.fear_greed <= (genome.extreme_fear_max + 7.0).max(25.0);

        let direct_coin_veto = is_extreme_fear && own_sm >= genome.sm_squeeze_long_pct;
        let is_btc_beta_follower = matches!(spec.idx, 1 | 2 | 3 | 10 | 23);
        let btc_whale_veto = is_btc_beta_follower && is_fear_zone && btc_sm >= 75.0;

        if direct_coin_veto || btc_whale_veto {
            return Some("EXTREME_FEAR_SM_SHORT_VETO");
        }
    }

    // 2. Weekend venue closure for US Equities & Metals
    if regime.session_us == "WEEKEND_CLOSED"
        && matches!(spec.group, AssetGroup::UsEquity | AssetGroup::Metals)
    {
        return Some("WEEKEND_MARKET_CLOSED");
    }

    // 3. Friday final 30m NY pre-close blocks brand-new US equity entries before weekend gap
    if (regime.is_friday_pre_close || regime.session_us == "FRIDAY_PRE_CLOSE")
        && spec.group == AssetGroup::UsEquity
    {
        return Some("FRIDAY_FINAL_30M_NO_NEW_US");
    }

    // 4. Active Tier-3 Macro Blackout or explicitly disabled US extended hours
    if regime.session_us == "MACRO_BLACKOUT"
        && matches!(spec.group, AssetGroup::UsEquity | AssetGroup::Metals)
    {
        return Some("MACRO_BLACKOUT");
    }
    if !regime.allow_us_entry && spec.group == AssetGroup::UsEquity {
        return Some("US_SESSION_CLOSED");
    }

    None
}

fn describe_hard_veto(
    veto: &str,
    spec: &InstrumentSpec,
    side: Side,
    intel: &IntelSnapshot,
    regime: &RegimeSummary,
) -> String {
    match veto {
        "EXTREME_FEAR_SM_SHORT_VETO" => format!(
            "EXTREME_FEAR_SM_SHORT_VETO: {} short blocked in extreme fear (F&G={:.0}, BTC_SM={:.0}%)",
            spec.inst_id, intel.fear_greed, intel.assets[0].smart_money_long_pct
        ),
        "WEEKEND_MARKET_CLOSED" => format!(
            "WEEKEND_MARKET_CLOSED: {} ({}) market closed for weekend session",
            spec.inst_id,
            spec.group.as_str()
        ),
        "FRIDAY_FINAL_30M_NO_NEW_US" => format!(
            "FRIDAY_FINAL_30M_NO_NEW_US: new {} {} blocked in final 30m before Friday NY close",
            spec.inst_id,
            side.as_str()
        ),
        "MACRO_BLACKOUT" => format!(
            "MACRO_BLACKOUT: {} entry paused around Tier-3 macro release '{}' ({}m)",
            spec.inst_id,
            intel.next_macro_title.trim(),
            intel.next_macro_blackout_in_min
        ),
        "US_SESSION_CLOSED" => format!(
            "US_SESSION_CLOSED: {} outside regular NY hours while allow_extended_hours_us=false (session={})",
            spec.inst_id, regime.session_us
        ),
        other => format!("{}: entry vetoed for {}", other, spec.inst_id),
    }
}

#[inline]
fn is_priority_account_or_holding_block(block_code: &str) -> bool {
    matches!(
        block_code,
        "KILL_SWITCH_ACTIVE"
            | "ENTRIES_PAUSED"
            | "DD_20PCT_FLATTEN_AND_PAUSE"
            | "MAX_DRAWDOWN_HALT"
            | "DD_15PCT_CLOSE_ONLY"
            | "STOPLOSS_STREAK_36H_PAUSED"
            | "ALREADY_HOLDING_SYMBOL"
            | "IN_FLIGHT_ORDER_EXISTS"
    )
}

#[allow(clippy::too_many_arguments)]
fn build_readiness_skip_reason(
    readiness: f64,
    required_readiness: f64,
    min_rdy: f64,
    setup_family: &str,
    side: Side,
    composite_forecast: f64,
    agree_strong: usize,
    oppose_strong: usize,
    rs_rank_24: usize,
    er_4h: f64,
    spread_bps_est: f64,
    short_cusum_active: bool,
    long_cusum_active: bool,
) -> String {
    if short_cusum_active && readiness >= min_rdy {
        return format!(
            "CUSUM_SHORT_DRIFT ({:.1} < {:.1} [{} {}]): short losing-streak CUSUM added +{:.0} readiness penalty above base {:.1}",
            readiness,
            required_readiness,
            setup_family,
            side.as_str(),
            CUSUM_READINESS_PENALTY,
            min_rdy
        );
    }
    if long_cusum_active && readiness >= min_rdy {
        return format!(
            "CUSUM_LONG_DRIFT ({:.1} < {:.1} [{} {}]): long losing-streak CUSUM added +{:.0} readiness penalty above base {:.1}",
            readiness,
            required_readiness,
            setup_family,
            side.as_str(),
            CUSUM_READINESS_PENALTY,
            min_rdy
        );
    }

    let detail = if oppose_strong > 0 {
        format!(
            "conflicting 1H/4H alpha signals (|f|={:.1}, agree={}, oppose={})",
            composite_forecast.abs(),
            agree_strong,
            oppose_strong
        )
    } else if composite_forecast.abs() < 4.0 {
        format!(
            "no active 1H/4H breakout, trend continuation, or >=2.2sigma reversal trigger (|f|={:.1}, ER4h={:.2})",
            composite_forecast.abs(),
            er_4h
        )
    } else if spread_bps_est > 15.0 {
        format!(
            "wide quote spread {:.1}bps (>15bps) & sub-threshold conviction (|f|={:.1}, RS#{}/24)",
            spread_bps_est,
            composite_forecast.abs(),
            rs_rank_24
        )
    } else if agree_strong == 0 {
        format!(
            "single-factor signal lacks multi-timeframe confirmation (|f|={:.1}, agree_strong=0, RS#{}/24)",
            composite_forecast.abs(),
            rs_rank_24
        )
    } else {
        format!(
            "moderate 1H/4H conviction below threshold (|f|={:.1}, agree={}, RS#{}/24)",
            composite_forecast.abs(),
            agree_strong,
            rs_rank_24
        )
    };

    format!(
        "READINESS_BELOW_THRESHOLD ({:.1} < {:.1} [{} {}]): {}",
        readiness,
        required_readiness,
        setup_family,
        side.as_str(),
        detail
    )
}

#[allow(clippy::too_many_arguments)]
pub fn rank_entry_candidates(
    alphas: &[AlphaOutput; 24],
    quotes: &[Option<LiveQuote>; 24],
    intel: &IntelSnapshot,
    regime: &RegimeSummary,
    bandit: &BanditCusumState,
    genome: &Genome,
    account: &AccountState,
    positions: &[OpenPosition],
    portfolio_risk: &PortfolioRiskSnapshot,
    target_margin_usd: f64,
    default_risk_pct: f64,
) -> Vec<EntryCandidate> {
    rank_entry_candidates_at(
        alphas,
        quotes,
        intel,
        regime,
        bandit,
        genome,
        account,
        positions,
        portfolio_risk,
        target_margin_usd,
        default_risk_pct,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn rank_entry_candidates_at(
    alphas: &[AlphaOutput; 24],
    quotes: &[Option<LiveQuote>; 24],
    intel: &IntelSnapshot,
    regime: &RegimeSummary,
    bandit: &BanditCusumState,
    genome: &Genome,
    account: &AccountState,
    positions: &[OpenPosition],
    portfolio_risk: &PortfolioRiskSnapshot,
    target_margin_usd: f64,
    default_risk_pct: f64,
    cutoff_ts_ms: Option<i64>,
) -> Vec<EntryCandidate> {
    let default_w = [0.24, 0.24, 0.20, 0.20, 0.12];
    let custom_genome_w = genome
        .weights
        .iter()
        .zip(default_w.iter())
        .any(|(a, b)| a.is_finite() && (*a - *b).abs() > 1e-6);
    let base_weights = if bandit.total_trades_observed > 0 {
        if custom_genome_w {
            let mut blended = [0.0; NUM_ALPHAS];
            for k in 0..NUM_ALPHAS {
                let gw = if genome.weights[k].is_finite() && genome.weights[k] > 0.0 {
                    genome.weights[k]
                } else {
                    0.0
                };
                if gw <= 1e-6 {
                    // Honor explicit wfo.rs signal decay/disable (`weight == 0.0`)!
                    blended[k] = 0.0;
                } else {
                    let bw = if bandit.effective_weights[k].is_finite() && bandit.effective_weights[k] > 0.0 {
                        bandit.effective_weights[k]
                    } else {
                        gw
                    };
                    blended[k] = 0.55 * gw + 0.45 * bw;
                }
            }
            sanitize_and_normalize_5(&blended, &genome.weights)
        } else {
            sanitize_and_normalize_5(&bandit.effective_weights, &genome.weights)
        }
    } else {
        let custom_bandit = bandit
            .effective_weights
            .iter()
            .zip(default_w.iter())
            .any(|(a, b)| (*a - *b).abs() > 1e-6);
        if custom_bandit && !custom_genome_w {
            sanitize_and_normalize_5(&bandit.effective_weights, &default_w)
        } else {
            sanitize_and_normalize_5(&genome.weights, &default_w)
        }
    };

    let intel_causal = match cutoff_ts_ms {
        Some(c) if c > 0 => is_intel_timestamp_causal(intel, c),
        _ => true,
    };

    let min_rdy = if genome.min_readiness.is_finite() && genome.min_readiness > 0.0 {
        genome.min_readiness
    } else {
        56.0
    };
    let aplus_min_rdy = if genome.aplus_min_readiness.is_finite() && genome.aplus_min_readiness > 0.0
    {
        genome.aplus_min_readiness.max(min_rdy + 4.0)
    } else {
        75.0_f64.max(min_rdy + 4.0)
    };

    let base_r = if genome.base_risk_pct.is_finite() && genome.base_risk_pct > 0.0 {
        genome
            .base_risk_pct
            .clamp(PERP_DEFAULT_RISK_PCT, PERP_ROUTINE_CAP_PCT)
    } else if default_risk_pct.is_finite() && default_risk_pct > 0.0 {
        default_risk_pct.clamp(PERP_DEFAULT_RISK_PCT, PERP_ROUTINE_CAP_PCT)
    } else {
        0.022
    };
    let aplus_r = if genome.aplus_risk_pct.is_finite() && genome.aplus_risk_pct > 0.0 {
        genome.aplus_risk_pct.clamp(base_r, PERP_APLUS_CAP_PCT)
    } else {
        0.035_f64.max(base_r)
    };
    let lev_bias = if genome.leverage_cap_bias.is_finite() && genome.leverage_cap_bias > 0.0 {
        genome.leverage_cap_bias.clamp(0.20, 1.00)
    } else {
        1.00
    };

    let mut candidates = Vec::with_capacity(NUM_ACTIVE_SWAPS);

    for (idx, spec) in ACTIVE_SWAPS.iter().enumerate() {
        let alpha = &alphas[idx];
        let cluster_reg = lookup_cluster_regime(regime, spec.cluster);
        let mut tilt = regime_alpha_tilt(cluster_reg);
        if alpha.scores[4].is_finite() && alpha.scores[4].abs() >= 11.0 {
            // Do not suppress a confirmed >=2.2sigma capitulation/climax reversal due to lagging trend label.
            tilt[4] = tilt[4].max(1.10);
        }

        let mut tilted_w = [0.0; NUM_ALPHAS];
        for k in 0..NUM_ALPHAS {
            tilted_w[k] = base_weights[k] * tilt[k];
        }
        let tilted_w = sanitize_and_normalize_5(&tilted_w, &base_weights);

        let mut clean_scores = [0.0; NUM_ALPHAS];
        let mut ws = [0.0; NUM_ALPHAS];
        let mut linear_forecast = 0.0;
        for k in 0..NUM_ALPHAS {
            let s = if alpha.scores[k].is_finite() {
                alpha.scores[k].clamp(-20.0, 20.0)
            } else {
                0.0
            };
            clean_scores[k] = s;
            linear_forecast += tilted_w[k] * s;
            let scale_k = if tilted_w[k] <= 1e-6 {
                0.0
            } else {
                (tilted_w[k] / PRIOR_WEIGHT_REF[k]).sqrt().clamp(0.55, 1.45)
            };
            ws[k] = (s * scale_k).clamp(-20.0, 20.0);
        }

        // Evaluate the 3 V10 setup archetypes symmetrically for Long (+) and Short (-):
        // 1. BREAKOUT: [0] INTRADAY_MOMENTUM + [2] SQUEEZE_IGNITION (+ aligned [3] TREND_CORE)
        let brk_core = if ws[0] * ws[2] > 0.0 {
            ws[0].signum() * (ws[0].abs().max(ws[2].abs()) + 0.35 * ws[0].abs().min(ws[2].abs()))
        } else if ws[0].abs() >= ws[2].abs() {
            ws[0] + 0.35 * ws[2]
        } else {
            ws[2] + 0.35 * ws[0]
        };
        let brk_score = (brk_core
            + if ws[3] * brk_core > 0.0 {
                0.20 * ws[3]
            } else {
                0.0
            })
        .clamp(-20.0, 20.0);

        // 2. CONTINUATION: [3] TREND_CORE + [1] PULLBACK_RECLAIM (+ aligned [0] INTRADAY_MOMENTUM)
        // Require an active timing trigger ([1] pullback/flag breakout or [0]/[2] momentum ignition)
        // AND directional 4H efficiency (`er_4h >= 0.20`), and do not enter continuation directly against
        // an active post-washout / post-climax V-recovery (`clean_scores[4]` opposite >= 4.0)!
        let er_4h_ok = !alpha.er_4h.is_finite() || alpha.er_4h >= 0.20;
        let has_cont_trigger = er_4h_ok
            && ((ws[1] * ws[3] > 0.0 && ws[1].abs() >= 5.0)
                || (ws[0] * ws[3] > 0.0 && ws[0].abs() >= 5.5)
                || (ws[2] * ws[3] > 0.0 && ws[2].abs() >= 6.5));
        let raw_cont_core = if has_cont_trigger && ws[3] * ws[1] > 0.0 {
            ws[3].signum() * (ws[3].abs().max(ws[1].abs()) + 0.38 * ws[3].abs().min(ws[1].abs()))
        } else if er_4h_ok && ws[1].abs() >= ws[3].abs() && ws[1] * ws[3] >= -1.0 {
            ws[1] + 0.40 * ws[3]
        } else if has_cont_trigger {
            ws[3] + 0.35 * ws[1]
        } else {
            // Intact macro trend awaiting 1H pullback reclaim or flag/range breakout trigger
            (0.45 * ws[3]).clamp(-7.2, 7.2)
        };
        let cont_core = if clean_scores[4] * raw_cont_core < 0.0 && clean_scores[4].abs() >= 4.0 {
            raw_cont_core * 0.45
        } else {
            raw_cont_core
        };
        let cont_score = (cont_core
            + if has_cont_trigger && ws[0] * cont_core > 0.0 {
                0.18 * ws[0]
            } else {
                0.0
            })
        .clamp(-20.0, 20.0);

        // 3. REVERSAL: [4] CLUSTER_RV (capitulation washout / climax blow-off / RV) + aligned [2] SQUEEZE_IGNITION
        let mut rev_core = ws[4];
        if rev_core.abs() >= 5.0 {
            if ws[2] * rev_core > 0.0 {
                rev_core += 0.35 * ws[2];
            }
            if ws[0] * rev_core < 0.0 && ws[0].abs() >= 8.0 {
                // Momentum still breaking hard against reversal -> attenuate falling-knife catch
                rev_core *= 0.38;
            }
        } else if ws[2].abs() >= 10.0 && ws[3] * ws[2] < -2.0 && ws[0].abs() < ws[2].abs() {
            rev_core = 0.88 * ws[2];
        }
        let rev_score = rev_core.clamp(-20.0, 20.0);

        let (setup_family, arch_forecast): (&'static str, f64) =
            if brk_score.abs() < 0.8 && cont_score.abs() < 0.8 && rev_score.abs() < 0.8 {
                let fam = if alpha.er_4h.is_finite() && alpha.er_4h >= 0.40 {
                    "CONTINUATION"
                } else if clean_scores[4].abs() > clean_scores[0].abs() {
                    "REVERSAL"
                } else {
                    "BREAKOUT"
                };
                (fam, linear_forecast)
            } else if rev_score.abs() >= brk_score.abs() && rev_score.abs() >= cont_score.abs() {
                ("REVERSAL", rev_score)
            } else if brk_score.abs() >= cont_score.abs() {
                ("BREAKOUT", brk_score)
            } else {
                ("CONTINUATION", cont_score)
            };

        let side = if arch_forecast > 0.0 {
            Side::Long
        } else if arch_forecast < 0.0 {
            Side::Short
        } else if linear_forecast < 0.0 {
            Side::Short
        } else if linear_forecast > 0.0 {
            Side::Long
        } else {
            let raw_sum: f64 = clean_scores.iter().sum();
            if raw_sum < 0.0 {
                Side::Short
            } else {
                Side::Long
            }
        };
        let dir = side.sign();

        let mut agree_strong = 0usize;
        let mut agree_mild = 0usize;
        let mut oppose_strong = 0usize;
        for (k, &s) in clean_scores.iter().enumerate() {
            let aligned = s * dir;
            if aligned >= 6.0 {
                agree_strong += 1;
                agree_mild += 1;
            } else if aligned >= 3.0 {
                agree_mild += 1;
            } else if aligned <= -6.0 {
                // On a confirmed REVERSAL, lagging 4H TREND_CORE [3] naturally reflects the prior move.
                if !(setup_family == "REVERSAL" && k == 3 && clean_scores[4] * dir >= 8.0) {
                    oppose_strong += 1;
                }
            }
        }

        let confluence_mult = if agree_strong >= 3 {
            1.10
        } else if agree_strong >= 2 {
            1.04
        } else {
            1.00
        };
        let mut raw_composite = if setup_family == "REVERSAL" {
            arch_forecast
        } else {
            0.78 * arch_forecast + 0.22 * (linear_forecast * 1.65).clamp(-20.0, 20.0)
        };

        // Anti-chop & symmetric climax/panic-exhaustion chasing guards (#147/#148):
        let er_val = if alpha.er_4h.is_finite() { alpha.er_4h } else { 0.25 };
        if setup_family != "REVERSAL" {
            // 1. Require genuine multi-pillar confirmation (`agree_strong >= 2`) for trend/breakout entries
            if agree_strong < 2 {
                raw_composite *= if agree_mild >= 2 { 0.74 } else { 0.62 };
            }
            // 2. Symmetrical acute shock chasing guard:
            //    - Never short BREAKOUT/CONTINUATION into the capitulation bottom of an acute `PANIC_FLUSH`!
            //    - Never buy BREAKOUT/CONTINUATION into the blow-off top of a low-ER `SQUEEZE_EXPANSION_UP` spike!
            if cluster_reg == "PANIC_FLUSH" && side == Side::Short && agree_strong < 4 {
                raw_composite *= 0.52;
            }
            if cluster_reg == "SQUEEZE_EXPANSION_UP"
                && side == Side::Long
                && (er_val < 0.50 || agree_strong < 4)
            {
                raw_composite *= 0.52;
            }
            // 3. Damp trend/breakout churn inside `CHOP_MEAN_REVERT` clusters unless asset itself has clean high-ER trend
            if cluster_reg == "CHOP_MEAN_REVERT" && !(er_val >= 0.44 && agree_strong >= 2) {
                raw_composite *= 0.74;
            }
        }

        let composite_forecast = (raw_composite * confluence_mult).clamp(-20.0, 20.0);
        let abs_f = composite_forecast.abs();

        // Enforce strict causal quote timestamp filtering (reject quotes with ts_ms > cutoff_ts_ms!).
        let mut future_quote_blocked = false;
        let causal_quote: Option<&LiveQuote> = match (&quotes[idx], cutoff_ts_ms) {
            (Some(q), Some(cutoff)) if cutoff > 0 && q.ts_ms > cutoff => {
                future_quote_blocked = true;
                None
            }
            (Some(q), _) => Some(q),
            (None, _) => None,
        };

        let spread_bps_est = match causal_quote {
            Some(q) if q.bid1 > 0.0 && q.ask1 >= q.bid1 => {
                let mid = 0.5 * (q.bid1 + q.ask1);
                if mid > 0.0 {
                    ((q.ask1 - q.bid1) / mid) * 10_000.0
                } else {
                    4.0
                }
            }
            Some(_) => 25.0,
            None => {
                if future_quote_blocked {
                    25.0
                } else {
                    4.0
                }
            }
        };
        let spread_pts = if spread_bps_est <= 15.0 {
            5.0 * (1.0 - (spread_bps_est / 15.0).clamp(0.0, 1.0))
        } else {
            -((spread_bps_est - 15.0) * 0.4).min(4.0)
        };
        let l2_imb = if future_quote_blocked {
            0.0
        } else if alpha.l2_imbalance.is_finite() {
            alpha.l2_imbalance.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let l2_pts = (l2_imb * dir * 3.0).clamp(-2.0, 3.0);

        let gate = (abs_f / 4.5).clamp(0.0, 1.0);
        let norm_f = (abs_f / 20.0).clamp(0.0, 1.0);
        let forecast_pts = 66.5 * norm_f.powf(1.52);
        let rev_solo_bonus = if setup_family == "REVERSAL" && clean_scores[4] * dir >= 13.5 {
            7.0
        } else {
            0.0
        };
        let conf_pts = ((match agree_strong {
            n if n >= 3 => 15.0,
            2 => 9.0,
            1 if agree_mild >= 2 => 5.0,
            1 => 1.0,
            _ => 0.0,
        } + rev_solo_bonus)
            - (oppose_strong as f64 * 6.5).min(13.0))
            * gate;

        let rank_clamped = if (1..=NUM_ACTIVE_SWAPS).contains(&alpha.rs_rank_24) {
            alpha.rs_rank_24 as f64
        } else {
            12.5
        };
        let rs_align = if setup_family == "REVERSAL" {
            // Post-washout Long reversals want oversold rank; post-climax Short reversals want overbought rank.
            if side == Side::Long {
                ((rank_clamped - 1.0) / 23.0).clamp(0.25, 1.0)
            } else {
                ((24.0 - rank_clamped) / 23.0).clamp(0.25, 1.0)
            }
        } else if side == Side::Long {
            ((24.0 - rank_clamped) / 23.0).clamp(0.0, 1.0)
        } else {
            ((rank_clamped - 1.0) / 23.0).clamp(0.0, 1.0)
        };
        let rs_pts = 8.0 * rs_align * gate;
        let micro_pts = (0.85 * spread_pts + l2_pts) * gate;

        // Zero arbitrary chg_24h chase penalty ("不能因为已经涨了就排除")!
        let readiness = (forecast_pts + conf_pts + rs_pts + micro_pts).clamp(0.0, 100.0);

        // V10 Section 3.2: Profitable trades never take partial reductions; default to RunnerPure monotonic trailing!
        let suggested_profile = match genome.default_profile {
            ExitProfile::SwingHybrid => ExitProfile::RunnerPure,
            other => other,
        };

        let short_cusum_active = side == Side::Short && bandit.short_drift_alert;
        let long_cusum_active = side == Side::Long && bandit.long_drift_alert;
        let cusum_penalty_active = short_cusum_active || long_cusum_active;

        let elite_aplus_threshold = (aplus_min_rdy + 4.0).max(79.5);
        let regime_clean_for_aplus = if setup_family == "REVERSAL" {
            clean_scores[4].abs() >= 16.5
        } else {
            er_val >= 0.42 || (er_val >= 0.32 && cluster_reg != "CHOP_MEAN_REVERT")
        };
        let top_rs_for_aplus = if setup_family == "REVERSAL" {
            (side == Side::Long && alpha.rs_rank_24 >= 21)
                || (side == Side::Short && alpha.rs_rank_24 <= 4)
        } else {
            (side == Side::Long && alpha.rs_rank_24 <= 6)
                || (side == Side::Short && alpha.rs_rank_24 >= 19)
        };
        // Note: Pure CONTINUATION pullbacks only activate 2 pillars ([1] PULLBACK_RECLAIM + [3] TREND_CORE),
        // so `agree_strong >= 2 && setup_family == "CONTINUATION"` must qualify for A+ when readiness >= elite!
        let multi_alpha_clean = oppose_strong == 0
            && spread_bps_est <= 11.0
            && regime_clean_for_aplus
            && top_rs_for_aplus
            && (agree_strong >= 3
                || (setup_family == "CONTINUATION"
                    && agree_strong >= 2
                    && er_val >= 0.35
                    && readiness >= elite_aplus_threshold)
                || (agree_strong >= 2 && agree_mild >= 3 && readiness >= elite_aplus_threshold)
                || (setup_family == "REVERSAL"
                    && clean_scores[4].abs() >= 16.8
                    && (agree_strong >= 2 || alpha.rs_rank_24 == 1 || alpha.rs_rank_24 == NUM_ACTIVE_SWAPS)
                    && readiness >= (aplus_min_rdy + 5.0).max(81.0)));
        let is_aplus = readiness >= aplus_min_rdy && multi_alpha_clean;

        // During Mon-Thu NY 15:30..16:00 ET pre-close 30m window (`exits.rs` immediately tightens non-BE
        // US stops to 1.3*ATR_1H), require A+ readiness for brand-new US equity entries; regular & extended
        // hours (23.5h/day) use normal `min_rdy`!
        let pre_close_us_buffer =
            regime.session_us == "PRE_CLOSE_WINDOW" && spec.group == AssetGroup::UsEquity;

        let base_req_rdy = if pre_close_us_buffer {
            aplus_min_rdy
        } else {
            min_rdy
        };
        let required_readiness = if cusum_penalty_active {
            base_req_rdy + CUSUM_READINESS_PENALTY
        } else {
            base_req_rdy
        };

        let sym_w = if genome.symbol_weights[idx].is_finite() && genome.symbol_weights[idx] > 0.0 {
            genome.symbol_weights[idx].clamp(0.50, 1.50)
        } else {
            1.0
        };

        let mut eff_risk_pct = if is_aplus {
            let frac =
                ((readiness - aplus_min_rdy) / (96.0 - aplus_min_rdy).max(6.0)).clamp(0.0, 1.0);
            let floor_aplus = base_r.max(0.0225).min(aplus_r);
            let cap_aplus = aplus_r.min(0.0285);
            ((floor_aplus + frac * (cap_aplus - floor_aplus).max(0.0)) * sym_w)
                .clamp(PERP_DEFAULT_RISK_PCT, PERP_APLUS_CAP_PCT)
        } else {
            let frac = if readiness >= min_rdy {
                ((readiness - min_rdy) / (aplus_min_rdy - min_rdy).max(5.0)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let routine_lo = PERP_DEFAULT_RISK_PCT;
            let routine_hi = base_r.clamp(PERP_DEFAULT_RISK_PCT, PERP_ROUTINE_CAP_PCT);
            ((routine_lo + frac * (routine_hi - routine_lo)) * sym_w)
                .clamp(PERP_DEFAULT_RISK_PCT, PERP_ROUTINE_CAP_PCT)
        };

        let mut eff_target_margin_usd =
            if target_margin_usd.is_finite() && target_margin_usd > 0.0 {
                target_margin_usd
            } else {
                0.0
            };
        if cusum_penalty_active {
            eff_risk_pct *= CUSUM_RISK_SCALE;
            eff_target_margin_usd *= CUSUM_RISK_SCALE;
        }

        let fallback_quote;
        let quote_ref: &LiveQuote = match causal_quote {
            Some(q) => q,
            None => {
                fallback_quote = LiveQuote {
                    inst_id: spec.inst_id.to_string(),
                    ..LiveQuote::default()
                };
                &fallback_quote
            }
        };

        let ref_px = if quote_ref.bid1 > 0.0 && quote_ref.ask1 > 0.0 {
            0.5 * (quote_ref.bid1 + quote_ref.ask1)
        } else if quote_ref.mark_px > 0.0 {
            quote_ref.mark_px
        } else if quote_ref.last_px > 0.0 {
            quote_ref.last_px
        } else {
            0.0
        };

        let raw_sl_dist =
            if alpha.suggested_sl_dist_px.is_finite() && alpha.suggested_sl_dist_px > 0.0 {
                alpha.suggested_sl_dist_px
            } else if alpha.atr_1h.is_finite() && alpha.atr_1h > 0.0 {
                genome.sl_atr_mult_1h.max(1.0) * alpha.atr_1h
            } else if alpha.atr_4h.is_finite() && alpha.atr_4h > 0.0 {
                1.8 * alpha.atr_4h
            } else {
                ref_px * 0.025
            };
        let sl_dist = raw_sl_dist.max(2.0 * spec.tick_sz);

        let sl_px = if ref_px > 0.0 {
            if side == Side::Long {
                (ref_px - sl_dist).max(spec.tick_sz)
            } else {
                ref_px + sl_dist
            }
        } else {
            0.0
        };

        let tp_px = if ref_px > 0.0 && suggested_profile == ExitProfile::ScalpTarget {
            let tp_r = if genome.tp_reward_r.is_finite() && genome.tp_reward_r > 0.5 {
                genome.tp_reward_r
            } else {
                1.8
            };
            let raw_tp = ref_px + dir * tp_r * sl_dist;
            if raw_tp > spec.tick_sz {
                Some(raw_tp)
            } else {
                None
            }
        } else {
            None
        };

        let max_lever_req = ((spec.max_lever as f64) * lev_bias)
            .round()
            .clamp(1.0, MAX_STANDARD_LEVERAGE as f64) as u32;

        // Evaluate sizing without mutating portfolio_risk (P09 invariant: zero proposal slot stealing!).
        let sizing = crate::risk::solve_entry_sizing(
            spec,
            side,
            quote_ref,
            None,
            sl_px,
            tp_px,
            eff_target_margin_usd,
            eff_risk_pct,
            is_aplus,
            max_lever_req,
            account,
            positions,
            portfolio_risk,
        );

        let hard_veto =
            check_hard_flow_or_session_veto(spec, side, intel, intel_causal, regime, genome);
        let insufficient_bars = alpha.rationale == "INSUFFICIENT_BARS";

        let (actionable, veto_code, skip_reason) = if future_quote_blocked {
            (
                false,
                "FUTURE_QUOTE_REJECTED".to_string(),
                format!(
                    "FUTURE_QUOTE_REJECTED: {} quote ts_ms exceeds causal scan cutoff",
                    spec.inst_id
                ),
            )
        } else if insufficient_bars {
            (
                false,
                "INSUFFICIENT_BARS".to_string(),
                format!(
                    "INSUFFICIENT_BARS: {} lacks causal 1H/4H bar history at scan timestamp",
                    spec.inst_id
                ),
            )
        } else if let Some(v) = hard_veto {
            (
                false,
                v.to_string(),
                describe_hard_veto(v, spec, side, intel, regime),
            )
        } else if !sizing.allowed && is_priority_account_or_holding_block(&sizing.block_code) {
            let code = sizing.block_code.clone();
            let reason = format!("RISK_GATE [{}]: {}", code, sizing.block_reason);
            (false, code, reason)
        } else if readiness < required_readiness {
            let (code, reason) = if pre_close_us_buffer && readiness >= min_rdy {
                (
                    "US_PRE_CLOSE_30M_BUFFER",
                    format!(
                        "US_PRE_CLOSE_30M_BUFFER ({:.1} < {:.1} A+ required): routine US equity entry deferred in final 30m before 16:00 ET close",
                        readiness,
                        required_readiness
                    ),
                )
            } else {
                let c = if short_cusum_active && readiness >= min_rdy {
                    "SHORT_CUSUM_DRIFT"
                } else if long_cusum_active && readiness >= min_rdy {
                    "LONG_CUSUM_DRIFT"
                } else {
                    "LOW_READINESS"
                };
                let r = build_readiness_skip_reason(
                    readiness,
                    required_readiness,
                    min_rdy,
                    setup_family,
                    side,
                    composite_forecast,
                    agree_strong,
                    oppose_strong,
                    alpha.rs_rank_24,
                    alpha.er_4h,
                    spread_bps_est,
                    short_cusum_active,
                    long_cusum_active,
                );
                (c, r)
            };
            (false, code.to_string(), reason)
        } else if !sizing.allowed {
            let code = if sizing.block_code.is_empty() {
                "RISK_SIZING_BLOCKED".to_string()
            } else {
                sizing.block_code.clone()
            };
            let reason = if sizing.block_reason.is_empty() {
                format!("RISK_GATE [{}]: entry blocked by pre-trade risk check", code)
            } else {
                format!("RISK_GATE [{}]: {}", code, sizing.block_reason)
            };
            (false, code, reason)
        } else {
            (true, String::new(), String::new())
        };

        let tier_tag = if is_aplus { "A+" } else { "STD" };
        let sl_pct = if ref_px > 0.0 {
            (sl_dist / ref_px) * 100.0
        } else {
            0.0
        };
        let cusum_note = if short_cusum_active {
            " cusum=SHORT_DRIFT(0.60x,+2.5rdy)"
        } else if long_cusum_active {
            " cusum=LONG_DRIFT(0.60x,+2.5rdy)"
        } else {
            ""
        };
        let veto_note = if veto_code.is_empty() {
            String::new()
        } else {
            format!(" veto={}", veto_code)
        };
        let alpha_note = if alpha.rationale.is_empty() {
            String::new()
        } else {
            format!(" | {}", alpha.rationale)
        };

        let rationale = format!(
            "family={}({}) reg={} f={:+.2}(agree={}) rdy={:.1}/{:.1} rs={}/24 sl={:.2}% lev={}x risk={:.2}% spr={:.1}bps{}{}{}",
            setup_family,
            tier_tag,
            cluster_reg,
            composite_forecast,
            agree_strong,
            readiness,
            required_readiness,
            alpha.rs_rank_24,
            sl_pct,
            sizing.leverage,
            eff_risk_pct * 100.0,
            spread_bps_est,
            cusum_note,
            veto_note,
            alpha_note
        );

        candidates.push(EntryCandidate {
            inst_id: spec.inst_id.to_string(),
            group: spec.group.as_str(),
            cluster: spec.cluster.as_str(),
            side,
            readiness,
            composite_forecast,
            alpha_scores: clean_scores,
            rs_rank_24: alpha.rs_rank_24,
            suggested_profile,
            sizing,
            actionable,
            veto_code,
            rationale,
            is_aplus,
            setup_family: setup_family.to_string(),
            skip_reason,
        });
    }

    // Sort descending by (actionable, readiness), with deterministic forecast/symbol tie-breakers.
    candidates.sort_by(|a, b| {
        b.actionable
            .cmp(&a.actionable)
            .then_with(|| b.readiness.total_cmp(&a.readiness))
            .then_with(|| {
                b.composite_forecast
                    .abs()
                    .total_cmp(&a.composite_forecast.abs())
            })
            .then_with(|| a.inst_id.cmp(&b.inst_id))
    });

    candidates
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::risk::PortfolioRiskSnapshot;
    use crate::types::{
        AccountState, AlphaOutput, BanditCusumState, ClusterId, ExitProfile, Genome,
        IntelSnapshot, LiveQuote, OpenPosition, Side, ACTIVE_SWAPS,
    };

    fn make_alphas() -> [AlphaOutput; 24] {
        std::array::from_fn(|i| AlphaOutput {
            scores: [0.0; 5],
            suggested_sl_dist_px: 1.8,
            atr_1h: 0.8,
            atr_4h: 1.6,
            er_4h: 0.25,
            rs_rank_24: i + 1,
            chg_1h_pct: 0.0,
            chg_4h_pct: 0.0,
            chg_24h_pct: 0.0,
            l2_imbalance: 0.0,
            rationale: "test".to_string(),
        })
    }

    fn make_quotes_at(ts_ms: i64) -> [Option<LiveQuote>; 24] {
        std::array::from_fn(|i| {
            let px: f64 = if i == 3 { 0.35 } else { 100.0 };
            let half = (px * 0.0001).max(ACTIVE_SWAPS[i].tick_sz);
            Some(LiveQuote {
                inst_id: ACTIVE_SWAPS[i].inst_id.to_string(),
                bid1: px - half,
                ask1: px + half,
                bid_sz1: 100.0,
                ask_sz1: 100.0,
                depth5_bid_usd: 200_000.0,
                depth5_ask_usd: 200_000.0,
                mark_px: px,
                last_px: px,
                open_24h: px * 0.99,
                funding_rate: 0.0001,
                ts_ms,
            })
        })
    }

    #[test]
    fn test_p04_regime_detection_dst_and_extended_hours_us() {
        let sat_utc_ms = 1_797_649_200_000_i64;
        let mut alphas = make_alphas();
        for a in alphas.iter_mut().take(4) {
            a.chg_4h_pct = 2.2;
            a.chg_1h_pct = 1.3;
            a.chg_24h_pct = 4.0;
            a.scores[2] = 12.0;
        }
        let mut intel = IntelSnapshot::default();
        intel.fear_greed = 15.0;

        let reg = detect_regime_and_session(sat_utc_ms, true, &alphas, &intel);
        assert_eq!(reg.session_us, "WEEKEND_CLOSED");
        assert!(!reg.allow_us_entry);
        assert_eq!(reg.cluster_regimes[0].0, ClusterId::CryptoMajor);
        assert_eq!(reg.cluster_regimes[0].1, "SQUEEZE_EXPANSION_UP");
        assert_eq!(reg.global_regime, "SQUEEZE_EXPANSION_UP");

        // Wednesday overnight/extended hours (04:00 UTC = Tuesday 23:00 EST): allow_extended_hours_us = true MUST allow US entries!
        let wed_overnight_ms = 1_797_393_600_000_i64;
        let ext_reg = detect_regime_and_session(wed_overnight_ms, true, &alphas, &intel);
        assert_eq!(ext_reg.session_us, "EXTENDED_ACTIVE");
        assert!(ext_reg.allow_us_entry);

        // Winter EST Friday 15:45 EST (20:45 UTC) & Summer EDT Friday 15:45 EDT (19:45 UTC)
        intel.fear_greed = 50.0;
        let fri_est = detect_regime_and_session(1_797_626_700_000, true, &alphas, &intel);
        assert_eq!(fri_est.session_us, "FRIDAY_PRE_CLOSE");
        assert!(fri_est.is_us_pre_close && fri_est.is_friday_pre_close && !fri_est.allow_us_entry);

        let fri_edt = detect_regime_and_session(1_784_317_500_000, true, &alphas, &intel);
        assert_eq!(fri_edt.session_us, "FRIDAY_PRE_CLOSE");
        assert!(fri_edt.is_us_pre_close && fri_edt.is_friday_pre_close && !fri_edt.allow_us_entry);

        // Tier-3 macro blackout during regular hours
        let mut macro_intel = intel.clone();
        macro_intel.next_macro_title = "FOMC Rate Decision".to_string();
        macro_intel.next_macro_blackout_in_min = 12;
        let blk = detect_regime_and_session(1_797_436_800_000, true, &alphas, &macro_intel);
        assert_eq!(blk.session_us, "MACRO_BLACKOUT");
        assert!(!blk.allow_us_entry);
    }

    #[test]
    fn test_p03_bandit_adaptation_and_p05_tabular_cusum() {
        let prior = [0.24, 0.24, 0.20, 0.20, 0.12];
        let mut st = BanditCusumState::default();
        for _ in 0..6 {
            update_bandit_and_cusum(&mut st, 0, false, 1.25, &prior);
        }
        for _ in 0..4 {
            update_bandit_and_cusum(&mut st, 3, true, -0.85, &prior);
        }

        let sum: f64 = st.effective_weights.iter().sum();
        assert!((sum - 1.0).abs() < 1e-12);
        for &w in &st.effective_weights {
            assert!((0.06 - 1e-12..=0.58 + 1e-12).contains(&w));
        }
        assert!(st.effective_weights[0] > 0.35);
        assert!(st.effective_weights[3] < 0.14);
        assert!(st.short_drift_alert);

        update_bandit_and_cusum(&mut st, 2, true, 1.20, &prior);
        assert!(st.short_drift_alert);
        update_bandit_and_cusum(&mut st, 2, true, 1.20, &prior);
        assert!(!st.short_drift_alert);
    }

    #[test]
    fn test_p06_p08_p09_candidate_ranking_vetoes_and_skip_reasons() {
        let wed_reg = 1_797_436_800_000_i64;
        let mut alphas = make_alphas();
        alphas[3].suggested_sl_dist_px = 0.006; // DOGE scaled SL
        let quotes = make_quotes_at(wed_reg);

        // 5 AI Semi leaders fire high-conviction long expansion -> zero slot stealing (P09)
        for &idx in &[8usize, 9, 12, 15, 19] {
            alphas[idx].scores = [15.0, 13.0, 8.0, 14.0, 0.0];
            alphas[idx].chg_1h_pct = 1.1;
            alphas[idx].chg_4h_pct = 2.1;
            alphas[idx].chg_24h_pct = 16.5; // +16.5% 24h rally: MUST NOT be penalized!
            alphas[idx].er_4h = 0.62;
            alphas[idx].rs_rank_24 = 2;
            alphas[idx].l2_imbalance = 0.40;
        }
        // SOL & MSTR shorts blocked by EXTREME_FEAR_SM_SHORT_VETO
        alphas[2].scores = [-14.0, -12.0, 0.0, -13.0, 0.0];
        alphas[2].rs_rank_24 = 23;
        alphas[10].scores = [-14.0, -12.0, 0.0, -13.0, 0.0];
        alphas[10].rs_rank_24 = 24;

        let mut intel = IntelSnapshot::default();
        intel.fear_greed = 14.0;
        intel.assets[0].smart_money_long_pct = 76.0;
        intel.assets[2].smart_money_long_pct = 72.0;

        let reg = detect_regime_and_session(wed_reg, true, &alphas, &intel);
        let mut bandit = BanditCusumState::default();
        bandit.short_drift_alert = true;
        let genome = Genome::default();
        let account = AccountState {
            total_eq_usd: 520.0,
            avail_usdt_usd: 480.0,
            ..AccountState::default()
        };
        let prisk = PortfolioRiskSnapshot {
            total_slots: 1,
            us_equity_slots: 1,
            dd_risk_mult: 1.0,
            ..PortfolioRiskSnapshot::default()
        };

        let ranked = rank_entry_candidates(
            &alphas,
            &quotes,
            &intel,
            &reg,
            &bandit,
            &genome,
            &account,
            &[],
            &prisk,
            95.0,
            0.024,
        );
        assert_eq!(ranked.len(), 24);

        // Every single non-actionable candidate MUST populate non-empty veto_code AND skip_reason!
        for c in &ranked {
            assert!(!c.setup_family.is_empty());
            assert!(!c.rationale.is_empty());
            if c.actionable {
                assert!(c.veto_code.is_empty());
                assert!(c.skip_reason.is_empty());
            } else {
                assert!(
                    !c.veto_code.is_empty(),
                    "Non-actionable {} missing veto_code",
                    c.inst_id
                );
                assert!(
                    !c.skip_reason.is_empty(),
                    "Non-actionable {} missing skip_reason",
                    c.inst_id
                );
            }
        }

        let actionable_semi: Vec<_> = ranked
            .iter()
            .filter(|c| c.cluster == "AI_SEMI" && c.actionable)
            .collect();
        assert_eq!(actionable_semi.len(), 5);
        for c in &actionable_semi {
            assert_eq!(c.suggested_profile, ExitProfile::RunnerPure);
            assert!(c.is_aplus);
        }

        let sol = ranked.iter().find(|c| c.inst_id == "SOL-USDT-SWAP").unwrap();
        assert_eq!(sol.side, Side::Short);
        assert_eq!(sol.veto_code, "EXTREME_FEAR_SM_SHORT_VETO");
        assert!(sol.skip_reason.contains("EXTREME_FEAR_SM_SHORT_VETO"));
        let mstr = ranked.iter().find(|c| c.inst_id == "MSTR-USDT-SWAP").unwrap();
        assert_eq!(mstr.veto_code, "EXTREME_FEAR_SM_SHORT_VETO");
    }

    #[test]
    fn test_v10_three_archetypes_bidirectional_reversal_and_quote_causality() {
        let eval_ts = 1_797_400_000_000_i64; // Extended-hours US timestamp
        let mut alphas = make_alphas();
        alphas[3].suggested_sl_dist_px = 0.006;

        // 1. BREAKOUT Short on AAPL (US Equity during extended hours -> allowed!)
        alphas[16].scores = [-14.5, 0.0, -13.0, -6.0, 0.0];
        alphas[16].rs_rank_24 = 22;

        // 2. CONTINUATION Long on META that already rose +18% in 24h -> high readiness, zero penalty!
        alphas[20].scores = [4.0, 13.5, 0.0, 15.5, 0.0];
        alphas[20].chg_24h_pct = 18.0;
        alphas[20].er_4h = 0.65;
        alphas[20].rs_rank_24 = 1;

        // 3. REVERSAL Long on ETH after -12% crash (lagging TREND_CORE = -11.0 must NOT cancel CLUSTER_RV = +16.0!)
        alphas[1].scores = [0.0, 0.0, 8.0, -11.0, 16.0];
        alphas[1].chg_24h_pct = -12.0;
        alphas[1].rs_rank_24 = 23;

        // 4. Future quote on BTC (ts_ms > eval_ts) -> MUST be rejected with FUTURE_QUOTE_REJECTED!
        alphas[0].scores = [16.0, 14.0, 12.0, 15.0, 0.0];
        alphas[0].rs_rank_24 = 2;

        let mut quotes = make_quotes_at(eval_ts);
        quotes[0].as_mut().unwrap().ts_ms = eval_ts + 30_000; // 30s in the future!

        let intel = IntelSnapshot::default();
        let reg = detect_regime_and_session(eval_ts, true, &alphas, &intel);
        assert_eq!(reg.session_us, "EXTENDED_ACTIVE");
        assert!(reg.allow_us_entry);

        let bandit = BanditCusumState::default();
        let mut genome = Genome::default();
        genome.symbol_weights[20] = 1.20; // Boost META symbol weight

        let account = AccountState {
            total_eq_usd: 1_000.0,
            avail_usdt_usd: 1_000.0,
            ..AccountState::default()
        };
        let open_pos = vec![OpenPosition {
            inst_id: "XAU-USDT-SWAP".to_string(),
            side: Side::Long,
            contracts: 10.0,
            entry_px: 100.0,
            mark_px: 102.0,
            current_sl_px: 101.0,
            sl_covered_contracts: 10.0,
            ..OpenPosition::default()
        }];
        let prisk = PortfolioRiskSnapshot {
            total_slots: 1,
            metals_slots: 1,
            dd_risk_mult: 1.0,
            ..PortfolioRiskSnapshot::default()
        };

        let ranked = rank_entry_candidates_at(
            &alphas,
            &quotes,
            &intel,
            &reg,
            &bandit,
            &genome,
            &account,
            &open_pos,
            &prisk,
            0.0,
            0.022,
            Some(eval_ts),
        );

        let aapl = ranked.iter().find(|c| c.inst_id == "AAPL-USDT-SWAP").unwrap();
        assert_eq!(aapl.setup_family, "BREAKOUT");
        assert_eq!(aapl.side, Side::Short);
        assert!(aapl.actionable, "Extended-hours AAPL short should be actionable: {}", aapl.skip_reason);

        let meta = ranked.iter().find(|c| c.inst_id == "META-USDT-SWAP").unwrap();
        assert_eq!(meta.setup_family, "CONTINUATION");
        assert_eq!(meta.side, Side::Long);
        assert!(meta.actionable && meta.is_aplus);
        assert!(meta.readiness >= 80.0);

        let eth = ranked.iter().find(|c| c.inst_id == "ETH-USDT-SWAP").unwrap();
        assert_eq!(eth.setup_family, "REVERSAL");
        assert_eq!(eth.side, Side::Long);
        assert!(eth.actionable, "Post-washout ETH reversal should be actionable: {}", eth.skip_reason);

        let btc = ranked.iter().find(|c| c.inst_id == "BTC-USDT-SWAP").unwrap();
        assert!(!btc.actionable);
        assert_eq!(btc.veto_code, "FUTURE_QUOTE_REJECTED");
        assert!(btc.skip_reason.contains("FUTURE_QUOTE_REJECTED"));

        let xau = ranked.iter().find(|c| c.inst_id == "XAU-USDT-SWAP").unwrap();
        assert!(!xau.actionable);
        assert_eq!(xau.veto_code, "ALREADY_HOLDING_SYMBOL");
        assert!(xau.skip_reason.contains("ALREADY_HOLDING_SYMBOL"));
    }

    #[test]
    fn test_symmetric_short_continuation_reversal_and_disabled_alpha_weight_parity() {
        let eval_ts = 1_797_400_000_000_i64;
        let mut alphas = make_alphas();
        alphas[3].suggested_sl_dist_px = 0.006;

        // 1. CONTINUATION Short on NVDA that already fell -18% in 24h -> high readiness, zero penalty!
        alphas[8].scores = [-4.5, -14.0, 0.0, -16.0, 0.0];
        alphas[8].chg_24h_pct = -18.0;
        alphas[8].er_4h = 0.66;
        alphas[8].rs_rank_24 = 24;

        // 2. REVERSAL Short on SOL after +15% climax blow-off (lagging TREND_CORE = +11.0 must NOT cancel CLUSTER_RV = -17.5!)
        alphas[2].scores = [0.0, 0.0, 0.0, 11.0, -17.5];
        alphas[2].chg_24h_pct = 15.0;
        alphas[2].rs_rank_24 = 1;

        // 3. Asset relying solely on disabled alpha [2] (`genome.weights[2] = 0.0`) -> must stay non-actionable!
        alphas[11].scores = [0.0, 0.0, 18.0, 0.0, 0.0];
        alphas[11].rs_rank_24 = 3;

        let quotes = make_quotes_at(eval_ts);
        let intel = IntelSnapshot::default();
        let reg = detect_regime_and_session(eval_ts, true, &alphas, &intel);
        let mut bandit = BanditCusumState::default();
        bandit.total_trades_observed = 12; // Exercise blended genome + bandit path with disabled weight == 0.0!

        let mut genome = Genome::default();
        genome.weights = [0.28, 0.28, 0.0, 0.28, 0.16]; // Explicitly disable alpha [2]

        let account = AccountState {
            total_eq_usd: 1_000.0,
            avail_usdt_usd: 1_000.0,
            ..AccountState::default()
        };
        let prisk = PortfolioRiskSnapshot {
            dd_risk_mult: 1.0,
            ..PortfolioRiskSnapshot::default()
        };

        let ranked = rank_entry_candidates_at(
            &alphas,
            &quotes,
            &intel,
            &reg,
            &bandit,
            &genome,
            &account,
            &[],
            &prisk,
            0.0,
            0.022,
            Some(eval_ts),
        );

        let nvda = ranked.iter().find(|c| c.inst_id == "NVDA-USDT-SWAP").unwrap();
        assert_eq!(nvda.setup_family, "CONTINUATION");
        assert_eq!(nvda.side, Side::Short);
        assert!(nvda.actionable && nvda.is_aplus, "Short continuation should be actionable A+: {}", nvda.skip_reason);
        assert!(nvda.readiness >= 80.0);

        let sol = ranked.iter().find(|c| c.inst_id == "SOL-USDT-SWAP").unwrap();
        assert_eq!(sol.setup_family, "REVERSAL");
        assert_eq!(sol.side, Side::Short);
        assert!(sol.actionable, "Climax short reversal should be actionable: {}", sol.skip_reason);

        let disabled = ranked
            .iter()
            .find(|c| c.inst_id == ACTIVE_SWAPS[11].inst_id)
            .unwrap();
        assert!(
            !disabled.actionable,
            "Disabled alpha weight == 0.0 must not fire actionable entry"
        );
        assert!(!disabled.skip_reason.is_empty());

        for c in &ranked {
            if c.actionable {
                assert!(c.veto_code.is_empty() && c.skip_reason.is_empty());
            } else {
                assert!(!c.veto_code.is_empty() && !c.skip_reason.is_empty());
            }
        }
    }
}
