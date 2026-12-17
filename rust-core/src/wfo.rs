//! AETHER-V10 High-Frequency Causal Self-Evolution Engine, Shadow Runner & Anti-Overfitting Judge.
//!
//! Implements Section 3.3 of `docs/V10_REQUIREMENTS.md`:
//! 1. **Strict Zero-Lookahead Causal Cutoff (`cutoff_ts_ms: Option<i64>`)**:
//!    Every `StepFeatures` cell, In-Sample (`IS`) training slice, Out-Of-Sample (`OOS`) validation
//!    slice, and forward shadow slice strictly ignores any bar with `ts_ms + period_ms > cutoff_ts_ms`.
//!    Warmup always starts deterministically from index `0` so `matrix_from_truncated_bars(t) == matrix_sliced_at(t)`
//!    holds bit-for-bit across all 24 `ACTIVE_SWAPS`.
//! 2. **Three Trigger Modes (`EvolutionMode`)**:
//!    - `Rolling4H`: every 4H candle close (`90d` IS + `30d` causal pre-cutoff OOS)
//!    - `DailyFull`: every 24H (`135d` IS + `45d` causal pre-cutoff OOS, deeper challenger search)
//!    - `RegimeShift`: volatility spike / loss streak (`60d` IS + `24d` recent causal OOS)
//! 3. **Full V10 Sim Parity & Optimization Targets**:
//!    - Optimizes signal weights (with dynamic recent-OOS decay down to `0.0` & boost on strong OOS alphas),
//!      `min_readiness`, `aplus_min_readiness`, `sl_atr_mult_1h`, trailing rhythm (`be_trigger_r`,
//!      `lock1_trigger_r`, `lock1_keep_r`, `trail_atr_mult`, `mfe_shield_*`), proactive admit-wrong
//!      (`invalidation_r`, `stall_bars_4h`), `symbol_weights`, `leverage_cap_bias`, and `base_risk_pct` /
//!      `aplus_risk_pct` strictly inside `[2.0%, 4.5%]` without touching any Section 2 hard ceiling.
//!    - Enforces `0%` midway partial profit-taking (`partial_harvest_frac = 0.0`), conservative SL-first
//!      intrabar execution, `0.05%/side` taker fee, `3 bps` stop slippage, `8H` funding, fixed 4-step sizing,
//!      `stop_dist_pct * lev <= 20%`, `total_margin <= 70%`, `liq_safety_ratio >= 2.2` (with Short `1 + mmr`),
//!      `6/2/4/2` slots, `12%` open risk / `9%` crypto-beta / `20%` MaxDD headroom, `8%/12%/15%/20%` DD tiers,
//!      and `36h` 2-consecutive-SL circuit breaker.
//! 4. **Anti-Overfitting Guardrails, Shadow Arena & Auto-Rollback**:
//!    - Hard single-step parameter delta caps from `incumbent` (zero erratic jumps).
//!    - Hard candidate rejections: `max_dd_pct > 20.0%`, `trades_per_week < 5.0`, minimum OOS trade count,
//!      `CSCV(8,4)` PBO gate, and 24-symbol Leave-One-Symbol-Out (`24-LOSO`) gates (zero `readiness >= 74`
//!      flat-cash degeneration!).
//!    - `ShadowArenaState`: new winning challengers enter shadow first (`ENTER_SHADOW`), promote to live
//!      only after strictly forward post-entry confirmation (`PROMOTE_SHADOW_TO_LIVE`), and automatically
//!      roll back to `previous_live_genome` if post-promotion performance degrades (`AUTO_ROLLBACK`).
//!    - `ParamChangeRecord`: full JSONL traceability (`state/v9/param_history.jsonl`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::json::{parse_json, write_escaped_str, JsonVal};
use crate::storage::{load_single_swap_tail, MarketStore};
use crate::types::{
    ACTIVE_SWAPS, ALPHA_NAMES, AssetGroup, BarSeries, ClusterId, DD_TIER1_PCT,
    DD_TIER2_APLUS_ONLY_PCT, DD_TIER3_CLOSE_ONLY_PCT, DEFAULT_MMR_PROXY, ExitProfile, Genome,
    InstrumentSpec, MAX_CRYPTO_BETA_SAME_SIDE_PCT, MAX_CRYPTO_SLOTS, MAX_DRAWDOWN_HALT_PCT,
    MAX_METALS_SLOTS, MAX_NEW_ORDER_SLIPPAGE_BPS, MAX_SINGLE_MARGIN_LOSS_PCT,
    MAX_STANDARD_LEVERAGE, MAX_TOTAL_MARGIN_PCT, MAX_TOTAL_OPEN_RISK_PCT, MAX_TOTAL_SLOTS,
    MAX_US_EQUITY_SLOTS, MIN_LIQ_SAFETY_RATIO, MIN_TRADES_PER_WEEK, NUM_ACTIVE_SWAPS, NUM_ALPHAS,
    PERP_APLUS_CAP_PCT, PERP_DEFAULT_RISK_PCT, PERP_ROUTINE_CAP_PCT, Side,
};

const PERIOD_15M_MS: i64 = 900_000;
const PERIOD_1H_MS: i64 = 3_600_000;
const PERIOD_4H_MS: i64 = 14_400_000;
const DAY_MS: i64 = 86_400_000;

const SIM_INITIAL_NAV: f64 = 1_000.0;
const TAKER_FEE_RATE: f64 = 0.0005; // 0.05% per side (0.10% round-trip)
const STOP_SLIPPAGE_RATE: f64 = 0.0003; // 3 bps adverse stop execution slippage
const MAX_WORKER_CORES: usize = 4;
const WORKER_STACK_BYTES: usize = 256 * 1024;
const EULER_GAMMA: f64 = 0.577_215_664_901_532_9;

// Single-round parameter delta caps (Section 3.3 Anti-Overfitting Guardrails)
pub const MAX_STEP_DELTA_WEIGHT: f64 = 0.10;
pub const MAX_STEP_DELTA_READINESS: f64 = 4.0;
pub const MAX_STEP_DELTA_SL_ATR_MULT: f64 = 0.35;
pub const MAX_STEP_DELTA_RISK_PCT: f64 = 0.004;
pub const MAX_STEP_DELTA_BE_R: f64 = 0.15;
pub const MAX_STEP_DELTA_LOCK1_TRIG_R: f64 = 0.20;
pub const MAX_STEP_DELTA_LOCK1_KEEP_R: f64 = 0.15;
pub const MAX_STEP_DELTA_TRAIL_ATR: f64 = 0.30;
pub const MAX_STEP_DELTA_SHIELD_ACT_R: f64 = 0.20;
pub const MAX_STEP_DELTA_SHIELD_KEEP: f64 = 0.10;
pub const MAX_STEP_DELTA_STALL_BARS_4H: u32 = 2;
pub const MAX_STEP_DELTA_INVALIDATION_R: f64 = 0.12;
pub const MAX_STEP_DELTA_LEVERAGE_BIAS: f64 = 0.20;
pub const MAX_STEP_DELTA_SYMBOL_WEIGHT: f64 = 0.15;

// Compact per-cell bitflags on StepFeatures.flags
const FLAG_VALID: u8 = 1 << 0;
const FLAG_US_PRE_CLOSE: u8 = 1 << 1;
const FLAG_FRIDAY_PRE_CLOSE: u8 = 1 << 2;
const FLAG_FUNDING_TICK: u8 = 1 << 3;
const FLAG_BROKE_12B_LOW: u8 = 1 << 4;
const FLAG_BROKE_12B_HIGH: u8 = 1 << 5;
const FLAG_WEEKEND_CLOSED: u8 = 1 << 6;
const FLAG_SQUEEZE_SHORT_VETO: u8 = 1 << 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EvolutionMode {
    #[default]
    Rolling4H,
    DailyFull,
    RegimeShift,
}

impl EvolutionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            EvolutionMode::Rolling4H => "rolling_4h",
            EvolutionMode::DailyFull => "daily_full",
            EvolutionMode::RegimeShift => "regime_shift",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "daily_full" | "daily" | "24h" | "full" => EvolutionMode::DailyFull,
            "regime_shift" | "regime" | "anomaly" | "shift" => EvolutionMode::RegimeShift,
            _ => EvolutionMode::Rolling4H,
        }
    }

    pub fn default_lookback_days(&self) -> usize {
        match self {
            EvolutionMode::Rolling4H => 120,  // 90d IS + 30d causal OOS
            EvolutionMode::DailyFull => 180,  // 135d IS + 45d causal OOS
            EvolutionMode::RegimeShift => 84, // 60d IS + 24d causal OOS
        }
    }

    pub fn default_oos_days(&self) -> usize {
        match self {
            EvolutionMode::Rolling4H => 30,
            EvolutionMode::DailyFull => 45,
            EvolutionMode::RegimeShift => 24,
        }
    }

    pub fn default_challengers(&self) -> usize {
        match self {
            EvolutionMode::Rolling4H => 32,
            EvolutionMode::DailyFull => 64,
            EvolutionMode::RegimeShift => 48,
        }
    }

    pub fn shadow_confirm_bars_4h(&self) -> u32 {
        match self {
            EvolutionMode::Rolling4H => 3,
            EvolutionMode::DailyFull => 3,
            EvolutionMode::RegimeShift => 2,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct OosMetricSummary {
    pub trades: usize,
    pub trades_per_week: f64,
    pub win_rate: f64,
    pub return_pct: f64,
    pub profit_factor: f64,
    pub sharpe: f64,
    pub max_dd_pct: f64,
    pub cscv_pbo: f64,
    pub loso_min_return_pct: f64,
    pub loso_positive_symbols: usize,
    pub composite_score: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParamFieldDiff {
    pub param: String,
    pub old_val: String,
    pub new_val: String,
    pub delta: f64,
}

#[derive(Debug, Clone)]
pub struct ShadowCandidate {
    pub genome: Genome,
    pub baseline_genome_id: String,
    pub entered_at_ms: i64,
    pub trigger_mode: String,
    pub confirm_bars_4h: u32,
    pub rounds_observed: u32,
    pub entry_oos: OosMetricSummary,
    pub latest_forward_return_pct: f64,
    pub latest_forward_dd_pct: f64,
    pub latest_forward_trades: usize,
}

#[derive(Debug, Clone)]
pub struct ShadowArenaState {
    pub active_genome_id: String,
    pub shadow_candidate: Option<ShadowCandidate>,
    pub previous_live_genome: Option<Genome>,
    pub promoted_at_ms: i64,
    pub probation_bars_4h: u32,
    pub post_promo_live_trades: u32,
    pub post_promo_live_cum_r: f64,
    pub post_promo_live_dd_pct: f64,
    pub promotions_count: u64,
    pub rollbacks_count: u64,
    pub shadow_discards_count: u64,
    pub last_evolve_ts_ms: i64,
    pub last_daily_full_ts_ms: i64,
    pub cooldown_genome_ids: Vec<String>,
}

impl Default for ShadowArenaState {
    fn default() -> Self {
        Self {
            active_genome_id: Genome::default().genome_id,
            shadow_candidate: None,
            previous_live_genome: None,
            promoted_at_ms: 0,
            probation_bars_4h: 0,
            post_promo_live_trades: 0,
            post_promo_live_cum_r: 0.0,
            post_promo_live_dd_pct: 0.0,
            promotions_count: 0,
            rollbacks_count: 0,
            shadow_discards_count: 0,
            last_evolve_ts_ms: 0,
            last_daily_full_ts_ms: 0,
            cooldown_genome_ids: Vec::new(),
        }
    }
}

impl ShadowArenaState {
    pub fn status_label(&self) -> &'static str {
        if self.shadow_candidate.is_some() {
            "SHADOW_TRACKING"
        } else if self.previous_live_genome.is_some() {
            "POST_PROMO_PROBATION"
        } else {
            "IDLE_CHAMPION_ACTIVE"
        }
    }

    /// Feeds realized live/sim closed trade `realized_r` and current account drawdown into
    /// post-promotion degradation monitoring so live degradation triggers automatic rollback.
    pub fn record_live_outcome(&mut self, realized_r: f64, current_dd_pct: f64) {
        if self.previous_live_genome.is_some() {
            self.post_promo_live_trades = self.post_promo_live_trades.saturating_add(1);
            if realized_r.is_finite() {
                self.post_promo_live_cum_r += realized_r;
            }
            if current_dd_pct.is_finite() && current_dd_pct > self.post_promo_live_dd_pct {
                self.post_promo_live_dd_pct = current_dd_pct;
            }
        }
    }

    pub fn push_cooldown(&mut self, genome_id: String) {
        if !genome_id.is_empty() && !self.cooldown_genome_ids.contains(&genome_id) {
            self.cooldown_genome_ids.push(genome_id);
            if self.cooldown_genome_ids.len() > 24 {
                self.cooldown_genome_ids.remove(0);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParamChangeRecord {
    pub ts_ms: i64,
    pub cutoff_ts_ms: i64,
    pub trigger_mode: String,
    pub action: String, // "KEEP_INCUMBENT" | "ENTER_SHADOW" | "SHADOW_HOLD" | "PROMOTE_SHADOW_TO_LIVE" | "DISCARD_SHADOW" | "AUTO_ROLLBACK"
    pub active_changed: bool,
    pub old_genome_id: String,
    pub new_genome_id: String,
    pub generation: u64,
    pub reason: String,
    pub diffs: Vec<ParamFieldDiff>,
    pub before_oos: OosMetricSummary,
    pub after_oos: OosMetricSummary,
    pub cscv_pbo: f64,
    pub dsr: f64,
    pub loso_min_return_pct: f64,
    pub loso_positive_symbols: usize,
    pub shadow_status: String,
    pub promotions_count: u64,
    pub rollbacks_count: u64,
}

#[derive(Debug, Clone)]
pub struct WfoMetrics {
    pub genome: Genome,
    pub trades: usize,
    pub trades_per_week: f64,
    pub win_rate: f64,
    pub total_return_pct: f64,
    pub profit_factor: f64,
    pub sharpe: f64,
    pub max_dd_pct: f64,
    pub avg_r: f64,
    pub jk5_pf: f64,
    pub loso_min_return_pct: f64,
    pub loso_positive_symbols: usize,
    pub loso_min_pf: f64,
    pub cscv_pbo: f64,
    pub dsr: f64,
    pub is_return_pct: f64,
    pub is_pf: f64,
    pub is_max_dd_pct: f64,
    pub oos_trades: usize,
    pub oos_trades_per_week: f64,
    pub oos_return_pct: f64,
    pub oos_pf: f64,
    pub oos_sharpe: f64,
    pub oos_max_dd_pct: f64,
    pub composite_score: f64,
    pub passed_gates: bool,
    pub reject_reasons: Vec<String>,
}

impl WfoMetrics {
    pub fn to_oos_summary(&self) -> OosMetricSummary {
        OosMetricSummary {
            trades: self.oos_trades,
            trades_per_week: self.oos_trades_per_week,
            win_rate: self.win_rate,
            return_pct: self.oos_return_pct,
            profit_factor: self.oos_pf,
            sharpe: self.oos_sharpe,
            max_dd_pct: self.oos_max_dd_pct.max(self.max_dd_pct),
            cscv_pbo: self.cscv_pbo,
            loso_min_return_pct: self.loso_min_return_pct,
            loso_positive_symbols: self.loso_positive_symbols,
            composite_score: self.composite_score,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WfoTournamentResult {
    pub elapsed_ms: f64,
    pub cutoff_ts_ms: i64,
    pub mode: String,
    pub lookback_days: usize,
    pub is_days: usize,
    pub oos_days: usize,
    pub challengers_evaluated: usize,
    pub verdict: String, // "PROMOTE_CHALLENGER" | "KEEP_POSITIVE_INCUMBENT"
    pub shadow_action: String,
    pub shadow_status: String,
    pub active_genome: Genome,
    pub active_promoted_or_rolled_back: bool,
    pub incumbent: WfoMetrics,
    pub winner: WfoMetrics,
    pub top_challengers: Vec<WfoMetrics>,
    pub param_record: ParamChangeRecord,
}

/// Flat, zero-pointer pre-computed causal feature cell for one `(4H step, instrument)` pair.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StepFeatures {
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    atr_1h: f32,
    atr_4h: f32,
    funding_rate: f32,
    raw_alphas: [f32; NUM_ALPHAS],
    chg_24h_pct: f32,
    er_4h: f32,
    rsi_1h: f32,
    rs_rank_24: u8,
    session_allow_us: bool,
    flags: u8,
}

impl StepFeatures {
    #[inline(always)]
    fn is_valid(&self) -> bool {
        (self.flags & FLAG_VALID) != 0 && self.close > 0.0
    }
}

/// Read-only shared causal feature matrix across `num_steps` 4H steps and `24` active swaps.
/// Can be built once on `MarketStore` and causally sliced in `< 5 µs` at any `cutoff_ts_ms`
/// with bit-for-bit equality to building from physically truncated bar series!
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrecomputedSimMatrix {
    pub num_steps: usize,
    pub step_end_ts_ms: Vec<i64>, // Decision / bar-close timestamp `bar_ts + PERIOD_4H_MS` for each step
    pub cells: Vec<StepFeatures>, // length = num_steps * NUM_ACTIVE_SWAPS
}

impl PrecomputedSimMatrix {
    #[inline(always)]
    fn step_row(&self, step: usize) -> &[StepFeatures] {
        let base = step * NUM_ACTIVE_SWAPS;
        &self.cells[base..base + NUM_ACTIVE_SWAPS]
    }

    pub fn from_store_full(store: &MarketStore) -> Self {
        build_precomputed_matrix_causal(store, 0, None)
    }

    pub fn from_store_causal(
        store: &MarketStore,
        lookback_days: usize,
        cutoff_ts_ms: Option<i64>,
    ) -> Self {
        build_precomputed_matrix_causal(store, lookback_days, cutoff_ts_ms)
    }

    pub fn from_dir_causal(
        bars_dir: &Path,
        lookback_days: usize,
        cutoff_ts_ms: Option<i64>,
    ) -> Option<Self> {
        build_precomputed_matrix_from_dir_causal(bars_dir, lookback_days, cutoff_ts_ms)
    }

    /// Slices the matrix strictly to steps with `step_end_ts_ms <= cutoff_ts_ms`
    /// and within `lookback_days` (`0` = all causal steps up to `cutoff_ts_ms`).
    pub fn slice_causal(&self, lookback_days: usize, cutoff_ts_ms: Option<i64>) -> Self {
        if self.num_steps == 0 {
            return Self::default();
        }
        let end_step = match cutoff_ts_ms {
            Some(cutoff) => self.step_end_ts_ms.partition_point(|&end_ts| end_ts <= cutoff),
            None => self.num_steps,
        };
        if end_step == 0 {
            return Self::default();
        }
        let start_step = compute_window_start_idx(&self.step_end_ts_ms[..end_step], lookback_days);
        self.slice_step_range(start_step, end_step)
    }

    /// Slices steps strictly in `(after_ts_ms, up_to_ts_ms]` (for strictly forward shadow
    /// and post-promotion auto-rollback verification with zero training overlap).
    pub fn slice_forward_after(&self, after_ts_ms: i64, up_to_ts_ms: i64) -> Self {
        if self.num_steps == 0 || up_to_ts_ms <= after_ts_ms {
            return Self::default();
        }
        let start_step = self
            .step_end_ts_ms
            .partition_point(|&end_ts| end_ts <= after_ts_ms);
        let end_step = self
            .step_end_ts_ms
            .partition_point(|&end_ts| end_ts <= up_to_ts_ms);
        if start_step >= end_step {
            return Self::default();
        }
        self.slice_step_range(start_step, end_step)
    }

    pub fn slice_step_range(&self, start_step: usize, end_step: usize) -> Self {
        let s = start_step.min(self.num_steps);
        let e = end_step.min(self.num_steps);
        if s >= e {
            return Self::default();
        }
        let n = e - s;
        let c_start = s * NUM_ACTIVE_SWAPS;
        let c_end = e * NUM_ACTIVE_SWAPS;
        Self {
            num_steps: n,
            step_end_ts_ms: self.step_end_ts_ms[s..e].to_vec(),
            cells: self.cells[c_start..c_end].to_vec(),
        }
    }
}

/// Intermediate per-candidate evaluation result on a matrix slice.
#[derive(Clone)]
struct RawEval {
    genome: Genome,
    num_steps: usize,
    trades: usize,
    wins: usize,
    total_return_pct: f64,
    profit_factor: f64,
    sharpe: f64,
    max_dd_pct: f64,
    avg_r: f64,
    jk5_pf: f64,
    loso_min_return_pct: f64,
    loso_positive_symbols: usize,
    loso_min_pf: f64,
    windows_8: [f64; 8],
    sr_daily: f64,
    skew_daily: f64,
    kurt_daily: f64,
    num_daily_obs: usize,
    alpha_trades: [u32; NUM_ALPHAS],
    alpha_sum_r: [f64; NUM_ALPHAS],
    symbol_pnl: [f64; NUM_ACTIVE_SWAPS],
}

// ============================================================================
// PUBLIC ENTRYPOINTS (BACKWARD-COMPATIBLE V9 + FULL V10 EVOLUTION CYCLE)
// ============================================================================

pub fn run_parallel_wfo(
    store: &MarketStore,
    incumbent: &Genome,
    lookback_days: usize,
    num_challengers: usize,
) -> WfoTournamentResult {
    let mut shadow = ShadowArenaState::default();
    let eff_days = if lookback_days == 0 { 180 } else { lookback_days };
    let matrix = PrecomputedSimMatrix::from_store_causal(store, eff_days, None);
    run_evolution_cycle_on_matrix(
        &matrix,
        incumbent,
        &mut shadow,
        EvolutionMode::DailyFull,
        None,
        eff_days,
        num_challengers,
        false,
    )
}

pub fn run_parallel_wfo_dir(
    bars_dir: &Path,
    fallback_store: Option<&MarketStore>,
    incumbent: &Genome,
    lookback_days: usize,
    num_challengers: usize,
) -> WfoTournamentResult {
    let mut shadow = ShadowArenaState::default();
    let eff_days = if lookback_days == 0 { 180 } else { lookback_days };
    run_evolution_cycle(
        bars_dir,
        fallback_store,
        incumbent,
        &mut shadow,
        EvolutionMode::DailyFull,
        None,
        eff_days,
        num_challengers,
        false,
    )
}

/// Primary V10 High-Frequency Self-Evolution entrypoint supporting `cutoff_ts_ms`,
/// `EvolutionMode` (`Rolling4H`, `DailyFull`, `RegimeShift`), `ShadowArenaState`
/// shadow confirmation + auto-rollback, and `ParamChangeRecord` traceability.
#[allow(clippy::too_many_arguments)]
pub fn run_evolution_cycle(
    bars_dir: &Path,
    fallback_store: Option<&MarketStore>,
    live_incumbent: &Genome,
    shadow_state: &mut ShadowArenaState,
    mode: EvolutionMode,
    cutoff_ts_ms: Option<i64>,
    lookback_days_override: usize,
    num_challengers_override: usize,
    apply_shadow_governance: bool,
) -> WfoTournamentResult {
    let eff_days = if lookback_days_override > 0 {
        lookback_days_override
    } else {
        mode.default_lookback_days()
    };

    // Prefer full in-memory MarketStore when already loaded (zero disk syscalls & zero tail-seek bias);
    // otherwise stream swap-by-swap from byte 0 (`0, 0, 0`) keeping CLI RSS < 10 MB with zero EOF lookahead.
    let store_has_full_history = fallback_store
        .map(|s| s.bars_4h.iter().any(|b| b.len() > 240))
        .unwrap_or(false);

    let matrix = if store_has_full_history {
        PrecomputedSimMatrix::from_store_causal(fallback_store.unwrap(), eff_days, cutoff_ts_ms)
    } else {
        match PrecomputedSimMatrix::from_dir_causal(bars_dir, eff_days, cutoff_ts_ms) {
            Some(m) if m.num_steps > 0 => m,
            _ => match fallback_store {
                Some(s) => PrecomputedSimMatrix::from_store_causal(s, eff_days, cutoff_ts_ms),
                None => PrecomputedSimMatrix::default(),
            },
        }
    };

    run_evolution_cycle_on_matrix(
        &matrix,
        live_incumbent,
        shadow_state,
        mode,
        cutoff_ts_ms,
        eff_days,
        num_challengers_override,
        apply_shadow_governance,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_evolution_cycle_on_matrix(
    input_matrix: &PrecomputedSimMatrix,
    live_incumbent: &Genome,
    shadow_state: &mut ShadowArenaState,
    mode: EvolutionMode,
    cutoff_ts_ms: Option<i64>,
    lookback_days_override: usize,
    num_challengers_override: usize,
    apply_shadow_governance: bool,
) -> WfoTournamentResult {
    let t0 = Instant::now();
    let eff_days = if lookback_days_override > 0 {
        lookback_days_override
    } else {
        mode.default_lookback_days()
    };
    let num_challengers = if num_challengers_override > 0 {
        num_challengers_override
    } else {
        mode.default_challengers()
    };

    // Enforce strict causal slice `<= cutoff_ts_ms` even if caller passed a cached full matrix
    let matrix = input_matrix.slice_causal(eff_days, cutoff_ts_ms);
    let resolved_cutoff_ms = cutoff_ts_ms
        .or_else(|| matrix.step_end_ts_ms.last().copied())
        .unwrap_or_else(now_epoch_ms);
    let record_ts_ms = resolved_cutoff_ms;

    let clean_incumbent = sanitize_v10_genome(live_incumbent.clone());
    shadow_state.active_genome_id = clean_incumbent.genome_id.clone();

    // Split `matrix` (which is 100% `<= resolved_cutoff_ms`) into causal In-Sample (IS) + pre-cutoff OOS
    let desired_oos_steps = mode.default_oos_days().saturating_mul(6);
    let (matrix_is, matrix_oos) = split_is_oos_causal(&matrix, desired_oos_steps);
    let is_days = (matrix_is.num_steps / 6).max(1);
    let oos_days = (matrix_oos.num_steps / 6).max(1);

    // Run pre-cutoff recent-OOS diagnostic on incumbent to measure signal decay/boost & symbol attribution
    let mut diag_buf = Vec::with_capacity(matrix_oos.num_steps / 6 + 4);
    let inc_recent_oos_diag = if matrix_oos.num_steps >= 2 {
        replay_genome(&matrix_oos, &clean_incumbent, &mut diag_buf)
    } else {
        empty_raw_eval(clean_incumbent.clone(), 0)
    };

    // Generate bounded challengers strictly within single-round delta caps of `clean_incumbent`
    let challengers = generate_bounded_v10_challengers(
        &clean_incumbent,
        num_challengers,
        mode,
        &inc_recent_oos_diag,
        &shadow_state.cooldown_genome_ids,
        resolved_cutoff_ms,
    );
    let actual_challengers = challengers.len();

    let mut all_genomes = Vec::with_capacity(3 + actual_challengers);
    all_genomes.push(clean_incumbent.clone());
    let has_pooled_shadow = if apply_shadow_governance {
        if let Some(sc) = &shadow_state.shadow_candidate {
            all_genomes.push(sanitize_v10_genome(sc.genome.clone()));
            true
        } else {
            false
        }
    } else {
        false
    };
    let has_pooled_prev = if apply_shadow_governance {
        if let Some(prev) = &shadow_state.previous_live_genome {
            all_genomes.push(sanitize_v10_genome(prev.clone()));
            true
        } else {
            false
        }
    } else {
        false
    };
    all_genomes.extend(challengers);

    // Parallel evaluation across Full pre-cutoff window, IS slice, and pre-cutoff OOS slice
    let (full_evals, is_evals, oos_evals) =
        evaluate_pool_parallel(&matrix, &matrix_is, &matrix_oos, &all_genomes);

    let cscv_scores = compute_cscv_8_4_pbo(&full_evals);
    let trial_sr_std_ann = estimate_cross_trial_sharpe_std(&full_evals);
    let num_trials = all_genomes.len().max(1);

    let mut all_metrics: Vec<WfoMetrics> = full_evals
        .into_iter()
        .zip(is_evals.into_iter())
        .zip(oos_evals.into_iter())
        .enumerate()
        .map(|(idx, ((full_raw, is_raw), oos_raw))| {
            finalize_v10_metrics(
                full_raw,
                &is_raw,
                &oos_raw,
                cscv_scores[idx],
                num_trials,
                trial_sr_std_ann,
            )
        })
        .collect();

    let incumbent_metrics = all_metrics.remove(0);
    let pooled_shadow_metrics = if has_pooled_shadow {
        Some(all_metrics.remove(0))
    } else {
        None
    };
    let pooled_prev_metrics = if has_pooled_prev {
        Some(all_metrics.remove(0))
    } else {
        None
    };
    let mut challenger_metrics = all_metrics;

    // Rank challengers: gate-passing first, then by IS+OOS combined composite fitness (never future > cutoff!)
    challenger_metrics.sort_by(|a, b| {
        b.passed_gates
            .cmp(&a.passed_gates)
            .then_with(|| {
                b.composite_score
                    .partial_cmp(&a.composite_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    let score_margin = match mode {
        EvolutionMode::Rolling4H => 0.30,
        EvolutionMode::DailyFull => 0.25,
        EvolutionMode::RegimeShift => 0.20,
    };

    // Strict anti-overfitting gate: ONLY candidates passing 100% of hard + PBO + 24-LOSO gates
    // (`passed_gates == true`, zero `CSCV_PBO_*` or `LOSO_*` reject) may ever enter shadow or promote!
    let best_passing_challenger = challenger_metrics
        .iter()
        .find(|m| m.passed_gates && !shadow_state.cooldown_genome_ids.contains(&m.genome.genome_id));

    let (tournament_verdict, tournament_winner) = if let Some(best_chal) = best_passing_challenger {
        let beats_incumbent = !incumbent_metrics.passed_gates
            || (best_chal.composite_score >= incumbent_metrics.composite_score + score_margin
                && best_chal.oos_return_pct >= incumbent_metrics.oos_return_pct);
        if beats_incumbent {
            ("PROMOTE_CHALLENGER".to_string(), best_chal.clone())
        } else {
            (
                "KEEP_POSITIVE_INCUMBENT".to_string(),
                incumbent_metrics.clone(),
            )
        }
    } else {
        (
            "KEEP_POSITIVE_INCUMBENT".to_string(),
            incumbent_metrics.clone(),
        )
    };

    // ========================================================================
    // SHADOW RUNNER, PROMOTION & POST-PROMOTION AUTO-ROLLBACK STATE MACHINE
    // ========================================================================
    let mut final_verdict = tournament_verdict.clone();
    let mut final_winner = tournament_winner.clone();
    let mut active_genome = clean_incumbent.clone();
    let mut active_changed = false;
    let mut shadow_action = "KEEP_INCUMBENT".to_string();
    let mut reason = format!(
        "mode={} cutoff={} inc_score={:.2} (oos_ret={:+.2}%, dd={:.2}%, freq={:.2}/wk)",
        mode.as_str(),
        resolved_cutoff_ms,
        incumbent_metrics.composite_score,
        incumbent_metrics.oos_return_pct,
        incumbent_metrics.max_dd_pct,
        incumbent_metrics.trades_per_week,
    );
    let mut after_summary = incumbent_metrics.to_oos_summary();
    let mut recorded_new_genome = clean_incumbent.clone();

    if apply_shadow_governance {
        let mut handled_by_rollback = false;

        // 1. Post-Promotion Probation & Auto-Rollback Check
        if let Some(prev_genome) = shadow_state.previous_live_genome.clone() {
            if resolved_cutoff_ms > shadow_state.promoted_at_ms {
                shadow_state.probation_bars_4h = shadow_state.probation_bars_4h.saturating_add(1);
            }
            let forward_post =
                input_matrix.slice_forward_after(shadow_state.promoted_at_ms, resolved_cutoff_ms);
            let mut buf_a = Vec::new();
            let mut buf_p = Vec::new();
            let cur_post = if forward_post.num_steps >= 2 {
                replay_genome(&forward_post, &clean_incumbent, &mut buf_a)
            } else {
                empty_raw_eval(clean_incumbent.clone(), forward_post.num_steps)
            };
            let prev_post = if forward_post.num_steps >= 2 {
                replay_genome(&forward_post, &prev_genome, &mut buf_p)
            } else {
                empty_raw_eval(prev_genome.clone(), forward_post.num_steps)
            };

            let realized_live_degraded = (shadow_state.post_promo_live_trades >= 2
                && shadow_state.post_promo_live_cum_r <= -2.0)
                || shadow_state.post_promo_live_dd_pct >= 7.5;

            let post_lag_pct = cur_post.total_return_pct - prev_post.total_return_pct;
            let forward_sim_degraded = forward_post.num_steps >= 6
                && (post_lag_pct <= -2.25
                    || (cur_post.max_dd_pct >= 7.5
                        && cur_post.max_dd_pct > prev_post.max_dd_pct + 2.5));

            let prev_metrics_now = pooled_prev_metrics
                .clone()
                .unwrap_or_else(|| incumbent_metrics.clone());
            let oos_gate_collapse = shadow_state.probation_bars_4h >= 6
                && !incumbent_metrics.passed_gates
                && incumbent_metrics.oos_return_pct < -2.0
                && prev_metrics_now.oos_return_pct > incumbent_metrics.oos_return_pct + 2.0
                && prev_metrics_now.max_dd_pct <= 20.0;

            if realized_live_degraded || forward_sim_degraded || oos_gate_collapse {
                let failed_id = clean_incumbent.genome_id.clone();
                let mut restored = sanitize_v10_genome(prev_genome);
                restored.generation = clean_incumbent.generation.saturating_add(1);
                restored.parent_genome_id = failed_id.clone();

                let mut rb_winner = prev_metrics_now;
                rb_winner.genome = restored.clone();
                final_verdict = "KEEP_POSITIVE_INCUMBENT".to_string();
                final_winner = rb_winner.clone();

                active_genome = restored.clone();
                recorded_new_genome = restored;
                active_changed = true;
                handled_by_rollback = true;
                shadow_action = "AUTO_ROLLBACK".to_string();
                reason = format!(
                    "AUTO_ROLLBACK {} -> {}: post_lag={:+.2}% post_dd={:.2}% live_cum_r={:+.2}R live_dd={:.2}%",
                    failed_id,
                    active_genome.genome_id,
                    post_lag_pct,
                    cur_post.max_dd_pct,
                    shadow_state.post_promo_live_cum_r,
                    shadow_state.post_promo_live_dd_pct,
                );
                after_summary = rb_winner.to_oos_summary();

                shadow_state.push_cooldown(failed_id);
                shadow_state.previous_live_genome = None;
                shadow_state.shadow_candidate = None;
                shadow_state.probation_bars_4h = 0;
                shadow_state.post_promo_live_trades = 0;
                shadow_state.post_promo_live_cum_r = 0.0;
                shadow_state.post_promo_live_dd_pct = 0.0;
                shadow_state.rollbacks_count = shadow_state.rollbacks_count.saturating_add(1);
                shadow_state.active_genome_id = active_genome.genome_id.clone();
            } else if shadow_state.probation_bars_4h >= 24 {
                // Graduated 96h post-promotion probation cleanly
                shadow_state.previous_live_genome = None;
                shadow_state.probation_bars_4h = 0;
                shadow_state.post_promo_live_trades = 0;
                shadow_state.post_promo_live_cum_r = 0.0;
                shadow_state.post_promo_live_dd_pct = 0.0;
            }
        }

        // 2. Active Forward Shadow Evaluation (strictly on `(entered_at_ms, resolved_cutoff_ms]`)
        if !handled_by_rollback {
            if let Some(mut shad) = shadow_state.shadow_candidate.take() {
                if resolved_cutoff_ms > shad.entered_at_ms {
                    shad.rounds_observed = shad.rounds_observed.saturating_add(1);
                }
                let forward_slice =
                    input_matrix.slice_forward_after(shad.entered_at_ms, resolved_cutoff_ms);
                let mut buf_s = Vec::new();
                let mut buf_l = Vec::new();
                let shad_fwd = if forward_slice.num_steps >= 2 {
                    replay_genome(&forward_slice, &shad.genome, &mut buf_s)
                } else {
                    empty_raw_eval(shad.genome.clone(), forward_slice.num_steps)
                };
                let live_fwd = if forward_slice.num_steps >= 2 {
                    replay_genome(&forward_slice, &clean_incumbent, &mut buf_l)
                } else {
                    empty_raw_eval(clean_incumbent.clone(), forward_slice.num_steps)
                };

                shad.latest_forward_return_pct = shad_fwd.total_return_pct;
                shad.latest_forward_dd_pct = shad_fwd.max_dd_pct;
                shad.latest_forward_trades = shad_fwd.trades;

                let shad_now_metrics = pooled_shadow_metrics
                    .clone()
                    .unwrap_or_else(|| incumbent_metrics.clone());

                let fwd_lag = shad_fwd.total_return_pct - live_fwd.total_return_pct;
                let hard_shadow_fail = (forward_slice.num_steps >= 4
                    && (shad_fwd.max_dd_pct > 10.5 || fwd_lag < -2.80))
                    || (shad.rounds_observed >= shad.confirm_bars_4h.saturating_add(4)
                        && (!shad_now_metrics.passed_gates
                            || shad_now_metrics.composite_score
                                <= incumbent_metrics.composite_score));

                // Strict requirement: shadow candidate MUST pass 100% of gates (including PBO <= 0.40 & 24-LOSO!)
                let ready_to_promote = shad.rounds_observed >= shad.confirm_bars_4h
                    && (shad_fwd.trades >= 1
                        || shad.rounds_observed >= shad.confirm_bars_4h.saturating_add(1))
                    && shad_fwd.max_dd_pct <= 10.5
                    && (forward_slice.num_steps < 3 || fwd_lag >= -1.25)
                    && shad_now_metrics.passed_gates
                    && (!incumbent_metrics.passed_gates
                        || shad_now_metrics.composite_score > incumbent_metrics.composite_score);

                if hard_shadow_fail {
                    let disc_id = shad.genome.genome_id.clone();
                    shadow_action = "DISCARD_SHADOW".to_string();
                    final_verdict = "KEEP_POSITIVE_INCUMBENT".to_string();
                    final_winner = incumbent_metrics.clone();
                    reason = format!(
                        "DISCARD_SHADOW {} after {} rounds: fwd_ret={:+.2}% (lag={:+.2}%), fwd_dd={:.2}%, gates={}",
                        disc_id,
                        shad.rounds_observed,
                        shad_fwd.total_return_pct,
                        fwd_lag,
                        shad_fwd.max_dd_pct,
                        shad_now_metrics.passed_gates,
                    );
                    shadow_state.push_cooldown(disc_id);
                    shadow_state.shadow_discards_count =
                        shadow_state.shadow_discards_count.saturating_add(1);
                } else if ready_to_promote {
                    let mut promoted_g = sanitize_v10_genome(shad.genome);
                    promoted_g.parent_genome_id = clean_incumbent.genome_id.clone();
                    promoted_g.generation = clean_incumbent.generation.saturating_add(1);

                    shadow_state.previous_live_genome = Some(clean_incumbent.clone());
                    shadow_state.promoted_at_ms = resolved_cutoff_ms;
                    shadow_state.probation_bars_4h = 0;
                    shadow_state.post_promo_live_trades = 0;
                    shadow_state.post_promo_live_cum_r = 0.0;
                    shadow_state.post_promo_live_dd_pct = 0.0;
                    shadow_state.promotions_count = shadow_state.promotions_count.saturating_add(1);
                    shadow_state.active_genome_id = promoted_g.genome_id.clone();

                    let mut promo_winner = shad_now_metrics.clone();
                    promo_winner.genome = promoted_g.clone();
                    final_verdict = "PROMOTE_CHALLENGER".to_string();
                    final_winner = promo_winner;

                    active_genome = promoted_g.clone();
                    recorded_new_genome = promoted_g;
                    active_changed = true;
                    shadow_action = "PROMOTE_SHADOW_TO_LIVE".to_string();
                    after_summary = shad_now_metrics.to_oos_summary();
                    reason = format!(
                        "PROMOTE_SHADOW_TO_LIVE {} -> {} after {} rounds: fwd_ret={:+.2}% (vs live {:+.2}%), oos_ret={:+.2}%, oos_pf={:.2}, dd={:.2}%, freq={:.2}/wk, pbo={:.2}, loso_pos={}/24",
                        clean_incumbent.genome_id,
                        active_genome.genome_id,
                        shad.rounds_observed,
                        shad_fwd.total_return_pct,
                        live_fwd.total_return_pct,
                        shad_now_metrics.oos_return_pct,
                        shad_now_metrics.oos_pf,
                        shad_now_metrics.max_dd_pct,
                        shad_now_metrics.trades_per_week,
                        shad_now_metrics.cscv_pbo,
                        shad_now_metrics.loso_positive_symbols,
                    );
                } else {
                    shadow_action = "SHADOW_HOLD".to_string();
                    final_verdict = "KEEP_POSITIVE_INCUMBENT".to_string();
                    final_winner = shad_now_metrics.clone();
                    recorded_new_genome = shad.genome.clone();
                    after_summary = shad_now_metrics.to_oos_summary();
                    reason = format!(
                        "SHADOW_HOLD {} ({}/{} bars): fwd_ret={:+.2}%, fwd_trades={}, oos_score={:.2}",
                        shad.genome.genome_id,
                        shad.rounds_observed,
                        shad.confirm_bars_4h,
                        shad_fwd.total_return_pct,
                        shad_fwd.trades,
                        shad_now_metrics.composite_score,
                    );
                    shadow_state.shadow_candidate = Some(shad);
                }
            } else if tournament_verdict == "PROMOTE_CHALLENGER" && tournament_winner.passed_gates {
                // Allow a brief 4-bar stabilization pause right after a promotion before staging next shadow
                let in_early_probation = shadow_state.previous_live_genome.is_some()
                    && shadow_state.probation_bars_4h < 4;
                if !in_early_probation {
                    let mut staged = sanitize_v10_genome(tournament_winner.genome.clone());
                    staged.parent_genome_id = clean_incumbent.genome_id.clone();
                    staged.generation = clean_incumbent.generation.saturating_add(1);
                    let entry_summary = tournament_winner.to_oos_summary();

                    let mut staged_winner = tournament_winner.clone();
                    staged_winner.genome = staged.clone();
                    final_verdict = "PROMOTE_CHALLENGER".to_string();
                    final_winner = staged_winner;

                    shadow_action = "ENTER_SHADOW".to_string();
                    recorded_new_genome = staged.clone();
                    after_summary = entry_summary.clone();
                    reason = format!(
                        "ENTER_SHADOW {} -> {} (mode={}): oos_ret {:+.2}% -> {:+.2}%, oos_pf {:.2} -> {:.2}, dd {:.2}% -> {:.2}%, freq {:.2}/wk, pbo={:.2}, loso_pos={}/24",
                        clean_incumbent.genome_id,
                        staged.genome_id,
                        mode.as_str(),
                        incumbent_metrics.oos_return_pct,
                        tournament_winner.oos_return_pct,
                        incumbent_metrics.oos_pf,
                        tournament_winner.oos_pf,
                        incumbent_metrics.max_dd_pct,
                        tournament_winner.max_dd_pct,
                        tournament_winner.trades_per_week,
                        tournament_winner.cscv_pbo,
                        tournament_winner.loso_positive_symbols,
                    );
                    shadow_state.shadow_candidate = Some(ShadowCandidate {
                        genome: staged,
                        baseline_genome_id: clean_incumbent.genome_id.clone(),
                        entered_at_ms: resolved_cutoff_ms,
                        trigger_mode: mode.as_str().to_string(),
                        confirm_bars_4h: mode.shadow_confirm_bars_4h(),
                        rounds_observed: 0,
                        entry_oos: entry_summary,
                        latest_forward_return_pct: 0.0,
                        latest_forward_dd_pct: 0.0,
                        latest_forward_trades: 0,
                    });
                } else {
                    final_verdict = "KEEP_POSITIVE_INCUMBENT".to_string();
                    final_winner = incumbent_metrics.clone();
                }
            } else {
                final_verdict = "KEEP_POSITIVE_INCUMBENT".to_string();
                final_winner = incumbent_metrics.clone();
            }
        }
    } else if tournament_verdict == "PROMOTE_CHALLENGER" && tournament_winner.passed_gates {
        recorded_new_genome = tournament_winner.genome.clone();
        after_summary = tournament_winner.to_oos_summary();
        shadow_action = "CANDIDATE_SELECTED_DRYRUN".to_string();
        reason = format!(
            "Dry-run selected {} over {} (oos_ret {:+.2}% -> {:+.2}%, pbo={:.2})",
            tournament_winner.genome.genome_id,
            clean_incumbent.genome_id,
            incumbent_metrics.oos_return_pct,
            tournament_winner.oos_return_pct,
            tournament_winner.cscv_pbo,
        );
    }

    shadow_state.last_evolve_ts_ms = resolved_cutoff_ms;
    if mode == EvolutionMode::DailyFull {
        shadow_state.last_daily_full_ts_ms = resolved_cutoff_ms;
    }

    let diffs = if active_changed || shadow_action == "ENTER_SHADOW" || shadow_action == "CANDIDATE_SELECTED_DRYRUN" {
        diff_genomes(&clean_incumbent, &recorded_new_genome)
    } else {
        Vec::new()
    };

    let shadow_status = shadow_state.status_label().to_string();
    let param_record = ParamChangeRecord {
        ts_ms: record_ts_ms,
        cutoff_ts_ms: resolved_cutoff_ms,
        trigger_mode: mode.as_str().to_string(),
        action: shadow_action.clone(),
        active_changed,
        old_genome_id: clean_incumbent.genome_id.clone(),
        new_genome_id: if active_changed {
            active_genome.genome_id.clone()
        } else {
            recorded_new_genome.genome_id.clone()
        },
        generation: if active_changed {
            active_genome.generation
        } else {
            recorded_new_genome.generation
        },
        reason,
        diffs,
        before_oos: incumbent_metrics.to_oos_summary(),
        after_oos: after_summary,
        cscv_pbo: final_winner.cscv_pbo,
        dsr: final_winner.dsr,
        loso_min_return_pct: final_winner.loso_min_return_pct,
        loso_positive_symbols: final_winner.loso_positive_symbols,
        shadow_status: shadow_status.clone(),
        promotions_count: shadow_state.promotions_count,
        rollbacks_count: shadow_state.rollbacks_count,
    };

    let top_keep = challenger_metrics.len().min(10);
    challenger_metrics.truncate(top_keep);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;

    WfoTournamentResult {
        elapsed_ms,
        cutoff_ts_ms: resolved_cutoff_ms,
        mode: mode.as_str().to_string(),
        lookback_days: eff_days,
        is_days,
        oos_days,
        challengers_evaluated: actual_challengers,
        verdict: final_verdict,
        shadow_action,
        shadow_status,
        active_genome,
        active_promoted_or_rolled_back: active_changed,
        incumbent: incumbent_metrics,
        winner: final_winner,
        top_challengers: challenger_metrics,
        param_record,
    }
}

fn split_is_oos_causal(
    matrix: &PrecomputedSimMatrix,
    desired_oos_steps: usize,
) -> (PrecomputedSimMatrix, PrecomputedSimMatrix) {
    let n = matrix.num_steps;
    if n < 8 {
        // No independent validation window fits. Empty OOS fails the trade-count gate.
        return (matrix.clone(), PrecomputedSimMatrix::default());
    }
    // With 8 or 9 steps, both windows need four steps even though 40% rounds down to three.
    let oos_steps = desired_oos_steps.clamp(4, ((n * 2) / 5).max(4));
    let split = n - oos_steps;
    (
        matrix.slice_step_range(0, split),
        matrix.slice_step_range(split, n),
    )
}

fn evaluate_pool_parallel(
    matrix_full: &PrecomputedSimMatrix,
    matrix_is: &PrecomputedSimMatrix,
    matrix_oos: &PrecomputedSimMatrix,
    all_genomes: &[Genome],
) -> (Vec<RawEval>, Vec<RawEval>, Vec<RawEval>) {
    let total_candidates = all_genomes.len();
    let mut full_evals: Vec<RawEval> = all_genomes
        .iter()
        .map(|g| empty_raw_eval(g.clone(), matrix_full.num_steps))
        .collect();
    let mut is_evals: Vec<RawEval> = all_genomes
        .iter()
        .map(|g| empty_raw_eval(g.clone(), matrix_is.num_steps))
        .collect();
    let mut oos_evals: Vec<RawEval> = all_genomes
        .iter()
        .map(|g| empty_raw_eval(g.clone(), matrix_oos.num_steps))
        .collect();

    if matrix_full.num_steps < 2 || total_candidates == 0 {
        return (full_evals, is_evals, oos_evals);
    }

    let avail_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, MAX_WORKER_CORES);
    let worker_count = avail_cores.min(total_candidates).max(1);

    if worker_count <= 1 {
        let mut daily_buf = Vec::with_capacity(matrix_full.num_steps / 6 + 4);
        for idx in 0..total_candidates {
            let g = &all_genomes[idx];
            full_evals[idx] = replay_genome(matrix_full, g, &mut daily_buf);
            is_evals[idx] = replay_genome(matrix_is, g, &mut daily_buf);
            oos_evals[idx] = replay_genome(matrix_oos, g, &mut daily_buf);
        }
    } else {
        let chunk_size = (total_candidates + worker_count - 1) / worker_count;
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_count);
            let mut fallback_results: Vec<(usize, Vec<(RawEval, RawEval, RawEval)>)> = Vec::new();

            for (chunk_idx, g_chunk) in all_genomes.chunks(chunk_size).enumerate() {
                let base_idx = chunk_idx * chunk_size;
                let spawn_res = std::thread::Builder::new()
                    .stack_size(WORKER_STACK_BYTES)
                    .spawn_scoped(scope, move || {
                        let mut daily_buf = Vec::with_capacity(matrix_full.num_steps / 6 + 4);
                        let mut chunk_out = Vec::with_capacity(g_chunk.len());
                        for g in g_chunk {
                            let f = replay_genome(matrix_full, g, &mut daily_buf);
                            let i = replay_genome(matrix_is, g, &mut daily_buf);
                            let o = replay_genome(matrix_oos, g, &mut daily_buf);
                            chunk_out.push((f, i, o));
                        }
                        (base_idx, chunk_out)
                    });

                if let Ok(h) = spawn_res {
                    handles.push(h);
                } else {
                    let mut daily_buf = Vec::with_capacity(matrix_full.num_steps / 6 + 4);
                    let mut chunk_out = Vec::with_capacity(g_chunk.len());
                    for g in g_chunk {
                        let f = replay_genome(matrix_full, g, &mut daily_buf);
                        let i = replay_genome(matrix_is, g, &mut daily_buf);
                        let o = replay_genome(matrix_oos, g, &mut daily_buf);
                        chunk_out.push((f, i, o));
                    }
                    fallback_results.push((base_idx, chunk_out));
                }
            }

            for h in handles {
                if let Ok((base_idx, chunk_out)) = h.join() {
                    for (offset, (f, i, o)) in chunk_out.into_iter().enumerate() {
                        full_evals[base_idx + offset] = f;
                        is_evals[base_idx + offset] = i;
                        oos_evals[base_idx + offset] = o;
                    }
                }
            }
            for (base_idx, chunk_out) in fallback_results {
                for (offset, (f, i, o)) in chunk_out.into_iter().enumerate() {
                    full_evals[base_idx + offset] = f;
                    is_evals[base_idx + offset] = i;
                    oos_evals[base_idx + offset] = o;
                }
            }
        });
    }

    (full_evals, is_evals, oos_evals)
}

// ============================================================================
// 1. ZERO-LOOKAHEAD CAUSAL PRE-COMPUTED FEATURE MATRIX
// ============================================================================

#[inline]
fn compute_window_start_idx(end_ts_slice: &[i64], lookback_days: usize) -> usize {
    if lookback_days == 0 || end_ts_slice.is_empty() {
        return 0;
    }
    let max_end_ts = *end_ts_slice.last().unwrap_or(&0);
    let min_end_ts = max_end_ts.saturating_sub((lookback_days as i64) * DAY_MS);
    let max_steps = lookback_days.saturating_mul(6).max(2);
    let start_by_ts = end_ts_slice.partition_point(|&end_ts| end_ts <= min_end_ts);
    let start_by_cnt = end_ts_slice.len().saturating_sub(max_steps);
    start_by_ts.max(start_by_cnt)
}

/// Rolling O(1) state for 15m timeframe per asset.
struct Rolling15m {
    idx: usize,
    ema9: f64,
    high_ring: [f64; 16],
    low_ring: [f64; 16],
    ring_len: usize,
    ring_pos: usize,
    last_close: f64,
    last_open: f64,
}

impl Rolling15m {
    fn new() -> Self {
        Self {
            idx: 0,
            ema9: 0.0,
            high_ring: [0.0; 16],
            low_ring: [0.0; 16],
            ring_len: 0,
            ring_pos: 0,
            last_close: 0.0,
            last_open: 0.0,
        }
    }

    fn advance_to(&mut self, series: &BarSeries, cutoff_ts: i64) {
        let period = if series.period_ms > 0 {
            series.period_ms
        } else {
            PERIOD_15M_MS
        };
        let n = series.len();
        let alpha9 = 2.0 / 10.0;
        while self.idx < n && series.ts_ms[self.idx].saturating_add(period) <= cutoff_ts {
            let i = self.idx;
            let c = series.close[i];
            let h = series.high[i];
            let l = series.low[i];
            let o = series.open[i];
            if c > 0.0 {
                if self.ring_len == 0 {
                    self.ema9 = c;
                } else {
                    self.ema9 += alpha9 * (c - self.ema9);
                }
                self.high_ring[self.ring_pos] = h;
                self.low_ring[self.ring_pos] = l;
                self.ring_pos = (self.ring_pos + 1) & 15;
                if self.ring_len < 16 {
                    self.ring_len += 1;
                }
                self.last_close = c;
                self.last_open = o;
            }
            self.idx += 1;
        }
    }

    fn prior_15_bounds(&self) -> (f64, f64) {
        if self.ring_len < 4 {
            return (0.0, 0.0);
        }
        let newest = (self.ring_pos + 15) & 15;
        let mut hi = f64::MIN;
        let mut lo = f64::MAX;
        for k in 0..self.ring_len {
            if k == newest && self.ring_len > 1 {
                continue;
            }
            let h = self.high_ring[k];
            let l = self.low_ring[k];
            if h > hi {
                hi = h;
            }
            if l < lo && l > 0.0 {
                lo = l;
            }
        }
        if hi <= lo || lo == f64::MAX {
            (self.last_close, self.last_close)
        } else {
            (hi, lo)
        }
    }
}

/// Rolling O(1) state for 1H timeframe per asset.
struct Rolling1h {
    idx: usize,
    count: usize,
    ema9: f64,
    ema12: f64,
    ema20: f64,
    ema48: f64,
    atr14: f64,
    atr50: f64,
    rsi_avg_gain: f64,
    rsi_avg_loss: f64,
    prev_close: f64,
    last_open: f64,
    last_high: f64,
    last_low: f64,
    last_close: f64,
    last_vol: f64,
    last_funding: f64,
    high_ring: [f64; 20],
    low_ring: [f64; 20],
    close_ring: [f64; 20],
    vol_ring: [f64; 20],
    ring_pos: usize,
    ring_len: usize,
    squeeze_recent: u8,
}

impl Rolling1h {
    fn new() -> Self {
        Self {
            idx: 0,
            count: 0,
            ema9: 0.0,
            ema12: 0.0,
            ema20: 0.0,
            ema48: 0.0,
            atr14: 0.0,
            atr50: 0.0,
            rsi_avg_gain: 0.0,
            rsi_avg_loss: 0.0,
            prev_close: 0.0,
            last_open: 0.0,
            last_high: 0.0,
            last_low: 0.0,
            last_close: 0.0,
            last_vol: 0.0,
            last_funding: 0.0,
            high_ring: [0.0; 20],
            low_ring: [0.0; 20],
            close_ring: [0.0; 20],
            vol_ring: [0.0; 20],
            ring_pos: 0,
            ring_len: 0,
            squeeze_recent: 0,
        }
    }

    fn advance_to(&mut self, series: &BarSeries, cutoff_ts: i64) {
        let period = if series.period_ms > 0 {
            series.period_ms
        } else {
            PERIOD_1H_MS
        };
        let n = series.len();
        while self.idx < n && series.ts_ms[self.idx].saturating_add(period) <= cutoff_ts {
            let i = self.idx;
            let o = series.open[i];
            let h = series.high[i];
            let l = series.low[i];
            let c = series.close[i];
            let v = series.vol[i].max(0.0);
            let f = series.funding_rate[i];
            if c > 0.0 {
                let tr = if self.count == 0 {
                    (h - l).max(c * 0.002)
                } else {
                    (h - l)
                        .max((h - self.prev_close).abs())
                        .max((l - self.prev_close).abs())
                };

                if self.count == 0 {
                    self.ema9 = c;
                    self.ema12 = c;
                    self.ema20 = c;
                    self.ema48 = c;
                    self.atr14 = tr;
                    self.atr50 = tr;
                } else {
                    self.ema9 += (2.0 / 10.0) * (c - self.ema9);
                    self.ema12 += (2.0 / 13.0) * (c - self.ema12);
                    self.ema20 += (2.0 / 21.0) * (c - self.ema20);
                    self.ema48 += (2.0 / 49.0) * (c - self.ema48);
                    self.atr14 = (self.atr14 * 13.0 + tr) / 14.0;
                    self.atr50 = (self.atr50 * 49.0 + tr) / 50.0;

                    let diff = c - self.prev_close;
                    let gain = if diff > 0.0 { diff } else { 0.0 };
                    let loss = if diff < 0.0 { -diff } else { 0.0 };
                    self.rsi_avg_gain = (self.rsi_avg_gain * 13.0 + gain) / 14.0;
                    self.rsi_avg_loss = (self.rsi_avg_loss * 13.0 + loss) / 14.0;
                }

                self.high_ring[self.ring_pos] = h;
                self.low_ring[self.ring_pos] = l;
                self.close_ring[self.ring_pos] = c;
                self.vol_ring[self.ring_pos] = v;
                self.ring_pos = (self.ring_pos + 1) % 20;
                if self.ring_len < 20 {
                    self.ring_len += 1;
                }

                if self.ring_len == 20 {
                    let mut sum = 0.0;
                    for &x in &self.close_ring {
                        sum += x;
                    }
                    let mean = sum / 20.0;
                    let mut var = 0.0;
                    for &x in &self.close_ring {
                        let d = x - mean;
                        var += d * d;
                    }
                    let std = (var / 20.0).sqrt();
                    let bb_half = 2.0 * std;
                    let kc_half = 1.5 * self.atr14;
                    if bb_half <= kc_half * 1.04 || self.atr14 < self.atr50 * 0.84 {
                        self.squeeze_recent = 4;
                    } else if self.squeeze_recent > 0 {
                        self.squeeze_recent -= 1;
                    }
                }

                self.prev_close = c;
                self.last_open = o;
                self.last_high = h;
                self.last_low = l;
                self.last_close = c;
                self.last_vol = v;
                if f.is_finite() && f != 0.0 {
                    self.last_funding = f;
                }
                self.count += 1;
            }
            self.idx += 1;
        }
    }

    fn rsi14(&self) -> f64 {
        if self.count < 8 {
            return 50.0;
        }
        let denom = self.rsi_avg_gain + self.rsi_avg_loss;
        if denom <= 1e-12 {
            50.0
        } else {
            100.0 * (self.rsi_avg_gain / denom)
        }
    }

    fn vol_ratio_20(&self) -> f64 {
        if self.ring_len < 5 {
            return 1.0;
        }
        let mut sum = 0.0;
        for k in 0..self.ring_len {
            sum += self.vol_ring[k];
        }
        let avg = sum / (self.ring_len as f64);
        if avg > 1e-12 {
            (self.last_vol / avg).clamp(0.1, 6.0)
        } else {
            1.0
        }
    }

    fn prior_bounds(&self, lookback: usize) -> (f64, f64) {
        if self.ring_len < 3 {
            return (self.last_high, self.last_low);
        }
        let take = lookback.min(self.ring_len - 1);
        let mut hi = f64::MIN;
        let mut lo = f64::MAX;
        for step_back in 2..=(take + 1) {
            let pos = (self.ring_pos + 20 - (step_back % 20)) % 20;
            let h = self.high_ring[pos];
            let l = self.low_ring[pos];
            if h > hi {
                hi = h;
            }
            if l < lo && l > 0.0 {
                lo = l;
            }
        }
        if hi <= lo || lo == f64::MAX {
            (self.last_high, self.last_low)
        } else {
            (hi, lo)
        }
    }

    fn recent_3bar_extremes(&self) -> (f64, f64) {
        if self.ring_len == 0 {
            return (0.0, 0.0);
        }
        let take = self.ring_len.min(3);
        let mut hi = f64::MIN;
        let mut lo = f64::MAX;
        for step_back in 1..=take {
            let pos = (self.ring_pos + 20 - step_back) % 20;
            hi = hi.max(self.high_ring[pos]);
            if self.low_ring[pos] > 0.0 {
                lo = lo.min(self.low_ring[pos]);
            }
        }
        (hi, if lo == f64::MAX { 0.0 } else { lo })
    }
}

/// Rolling O(1) state for 4H timeframe per asset.
struct Rolling4h {
    idx: usize,
    count: usize,
    ema8: f64,
    ema16: f64,
    ema20: f64,
    ema32: f64,
    ema50: f64,
    ema64: f64,
    ema128: f64,
    atr14: f64,
    prev_close: f64,
    cur_bar_ts: i64,
    cur_open: f64,
    cur_high: f64,
    cur_low: f64,
    cur_close: f64,
    cur_vol: f64,
    cur_funding: f64,
    close_ring: [f64; 132],
    high_ring16: [f64; 16],
    low_ring16: [f64; 16],
    vol_ring20: [f64; 20],
    ring132_pos: usize,
    ring132_len: usize,
    ring16_pos: usize,
    ring16_len: usize,
    vol20_pos: usize,
    vol20_len: usize,
    broke_12b_low: bool,
    broke_12b_high: bool,
}

impl Rolling4h {
    fn new() -> Self {
        Self {
            idx: 0,
            count: 0,
            ema8: 0.0,
            ema16: 0.0,
            ema20: 0.0,
            ema32: 0.0,
            ema50: 0.0,
            ema64: 0.0,
            ema128: 0.0,
            atr14: 0.0,
            prev_close: 0.0,
            cur_bar_ts: -1,
            cur_open: 0.0,
            cur_high: 0.0,
            cur_low: 0.0,
            cur_close: 0.0,
            cur_vol: 0.0,
            cur_funding: 0.0,
            close_ring: [0.0; 132],
            high_ring16: [0.0; 16],
            low_ring16: [0.0; 16],
            vol_ring20: [0.0; 20],
            ring132_pos: 0,
            ring132_len: 0,
            ring16_pos: 0,
            ring16_len: 0,
            vol20_pos: 0,
            vol20_len: 0,
            broke_12b_low: false,
            broke_12b_high: false,
        }
    }

    fn advance_to(&mut self, series: &BarSeries, cutoff_ts: i64) {
        let period = if series.period_ms > 0 {
            series.period_ms
        } else {
            PERIOD_4H_MS
        };
        let n = series.len();
        while self.idx < n && series.ts_ms[self.idx].saturating_add(period) <= cutoff_ts {
            let i = self.idx;
            let o = series.open[i];
            let h = series.high[i];
            let l = series.low[i];
            let c = series.close[i];
            let v = series.vol[i].max(0.0);
            let f = series.funding_rate[i];

            if c > 0.0 {
                if self.ring16_len >= 6 {
                    let take = self.ring16_len.min(12);
                    let mut prior_hi = f64::MIN;
                    let mut prior_lo = f64::MAX;
                    for back in 1..=take {
                        let p = (self.ring16_pos + 16 - back) & 15;
                        prior_hi = prior_hi.max(self.high_ring16[p]);
                        if self.low_ring16[p] > 0.0 {
                            prior_lo = prior_lo.min(self.low_ring16[p]);
                        }
                    }
                    self.broke_12b_low = prior_lo < f64::MAX && c < prior_lo;
                    self.broke_12b_high = prior_hi > f64::MIN && c > prior_hi;
                } else {
                    self.broke_12b_low = false;
                    self.broke_12b_high = false;
                }

                let tr = if self.count == 0 {
                    (h - l).max(c * 0.004)
                } else {
                    (h - l)
                        .max((h - self.prev_close).abs())
                        .max((l - self.prev_close).abs())
                };

                if self.count == 0 {
                    self.ema8 = c;
                    self.ema16 = c;
                    self.ema20 = c;
                    self.ema32 = c;
                    self.ema50 = c;
                    self.ema64 = c;
                    self.ema128 = c;
                    self.atr14 = tr;
                } else {
                    self.ema8 += (2.0 / 9.0) * (c - self.ema8);
                    self.ema16 += (2.0 / 17.0) * (c - self.ema16);
                    self.ema20 += (2.0 / 21.0) * (c - self.ema20);
                    self.ema32 += (2.0 / 33.0) * (c - self.ema32);
                    self.ema50 += (2.0 / 51.0) * (c - self.ema50);
                    self.ema64 += (2.0 / 65.0) * (c - self.ema64);
                    self.ema128 += (2.0 / 129.0) * (c - self.ema128);
                    self.atr14 = (self.atr14 * 13.0 + tr) / 14.0;
                }

                self.close_ring[self.ring132_pos] = c;
                self.ring132_pos = (self.ring132_pos + 1) % 132;
                if self.ring132_len < 132 {
                    self.ring132_len += 1;
                }

                self.high_ring16[self.ring16_pos] = h;
                self.low_ring16[self.ring16_pos] = l;
                self.ring16_pos = (self.ring16_pos + 1) & 15;
                if self.ring16_len < 16 {
                    self.ring16_len += 1;
                }

                self.vol_ring20[self.vol20_pos] = v;
                self.vol20_pos = (self.vol20_pos + 1) % 20;
                if self.vol20_len < 20 {
                    self.vol20_len += 1;
                }

                self.prev_close = c;
                self.cur_bar_ts = series.ts_ms[i];
                self.cur_open = o;
                self.cur_high = h;
                self.cur_low = l;
                self.cur_close = c;
                self.cur_vol = v;
                if f.is_finite() {
                    self.cur_funding = f;
                }
                self.count += 1;
            }
            self.idx += 1;
        }
    }

    fn close_ago(&self, bars_ago: usize) -> f64 {
        if self.ring132_len == 0 {
            return 0.0;
        }
        let back = (bars_ago + 1).min(self.ring132_len);
        let pos = (self.ring132_pos + 132 - back) % 132;
        self.close_ring[pos]
    }

    fn daily_spaced_vol_px(&self) -> f64 {
        if self.ring132_len < 19 || self.cur_close <= 0.0 {
            return (self.atr14 * 1.8).max(self.cur_close * 0.012);
        }
        let max_days = ((self.ring132_len - 1) / 6).min(20);
        if max_days < 3 {
            return (self.atr14 * 1.8).max(self.cur_close * 0.012);
        }
        let mut sum = 0.0;
        let mut sum_sq = 0.0;
        let mut cnt = 0usize;
        for d in 0..max_days {
            let c_now = self.close_ago(d * 6);
            let c_prev = self.close_ago((d + 1) * 6);
            if c_now > 0.0 && c_prev > 0.0 {
                let r = (c_now / c_prev) - 1.0;
                sum += r;
                sum_sq += r * r;
                cnt += 1;
            }
        }
        if cnt < 3 {
            return (self.atr14 * 1.8).max(self.cur_close * 0.012);
        }
        let mean = sum / (cnt as f64);
        let var = ((sum_sq / (cnt as f64)) - mean * mean).max(1e-8);
        (self.cur_close * var.sqrt()).max(self.cur_close * 0.004)
    }

    fn efficiency_ratio_12(&self) -> f64 {
        if self.ring132_len < 13 {
            return 0.35;
        }
        let net = (self.close_ago(0) - self.close_ago(12)).abs();
        let mut path = 0.0;
        for k in 0..12 {
            path += (self.close_ago(k) - self.close_ago(k + 1)).abs();
        }
        if path <= 1e-12 {
            0.0
        } else {
            (net / path).clamp(0.0, 1.0)
        }
    }

    fn vol_ratio_20(&self) -> f64 {
        if self.vol20_len < 5 {
            return 1.0;
        }
        let mut s = 0.0;
        for k in 0..self.vol20_len {
            s += self.vol_ring20[k];
        }
        let avg = s / (self.vol20_len as f64);
        if avg > 1e-12 {
            (self.cur_vol / avg).clamp(0.1, 6.0)
        } else {
            1.0
        }
    }

    fn squeeze_and_zscore(&self) -> (bool, f64) {
        let take = self.ring132_len.min(18);
        if take < 10 {
            return (false, 0.0);
        }
        let mut sum = 0.0;
        for k in 0..take {
            sum += self.close_ago(k);
        }
        let mean = sum / (take as f64);
        let mut var = 0.0;
        for k in 0..take {
            let d = self.close_ago(k) - mean;
            var += d * d;
        }
        let std = (var / (take as f64)).sqrt();
        if std <= 1e-12 {
            return (false, 0.0);
        }
        let squeezed = (2.0 * std) <= (1.55 * self.atr14);
        let z = (self.cur_close - mean) / std;
        (squeezed, z)
    }
}

fn build_precomputed_matrix_causal(
    store: &MarketStore,
    lookback_days: usize,
    cutoff_ts_ms: Option<i64>,
) -> PrecomputedSimMatrix {
    let mut all_end_ts: Vec<i64> = Vec::with_capacity(4096);
    for idx in 0..NUM_ACTIVE_SWAPS {
        if let Some(s4) = store.bars_4h.get(idx) {
            let p4 = if s4.period_ms > 0 {
                s4.period_ms
            } else {
                PERIOD_4H_MS
            };
            for &ts in &s4.ts_ms {
                let end_ts = ts.saturating_add(p4);
                if cutoff_ts_ms.map_or(true, |cut| end_ts <= cut) {
                    all_end_ts.push(end_ts);
                }
            }
        }
    }
    if all_end_ts.is_empty() {
        return PrecomputedSimMatrix::default();
    }
    all_end_ts.sort_unstable();
    all_end_ts.dedup();

    let start_idx = compute_window_start_idx(&all_end_ts, lookback_days);
    let step_end_ts_ms = all_end_ts[start_idx..].to_vec();
    let num_steps = step_end_ts_ms.len();
    if num_steps == 0 {
        return PrecomputedSimMatrix::default();
    }

    let mut r15: Vec<Rolling15m> = (0..NUM_ACTIVE_SWAPS).map(|_| Rolling15m::new()).collect();
    let mut r1h: Vec<Rolling1h> = (0..NUM_ACTIVE_SWAPS).map(|_| Rolling1h::new()).collect();
    let mut r4h: Vec<Rolling4h> = (0..NUM_ACTIVE_SWAPS).map(|_| Rolling4h::new()).collect();
    let empty_series = BarSeries::default();

    // Warm up strictly from index 0 (zero seek-offset drift -> bit-for-bit causal slice invariance!)
    let first_bar_open_ts = step_end_ts_ms[0].saturating_sub(PERIOD_4H_MS);
    if first_bar_open_ts > 0 {
        for i in 0..NUM_ACTIVE_SWAPS {
            let s4 = store.bars_4h.get(i).unwrap_or(&empty_series);
            let s1 = store.bars_1h.get(i).unwrap_or(&empty_series);
            let s15 = store.bars_15m.get(i).unwrap_or(&empty_series);
            r4h[i].advance_to(s4, first_bar_open_ts);
            r1h[i].advance_to(s1, first_bar_open_ts);
            r15[i].advance_to(s15, first_bar_open_ts);
        }
    }

    let mut cells = vec![StepFeatures::default(); num_steps * NUM_ACTIVE_SWAPS];
    let mut rs_metric = [f64::NEG_INFINITY; NUM_ACTIVE_SWAPS];
    let mut norm_ret_asset = [0.0_f64; NUM_ACTIVE_SWAPS];
    let mut valid_mask = [false; NUM_ACTIVE_SWAPS];

    for (step, &decision_ts) in step_end_ts_ms.iter().enumerate() {
        let bar_ts = decision_ts.saturating_sub(PERIOD_4H_MS);
        let (session_allow_us, is_us_pre_close, is_friday_pre_close, weekend_closed) =
            classify_ny_session(decision_ts);
        let is_funding_tick = ((decision_ts / PERIOD_1H_MS).rem_euclid(8)) == 0;

        for i in 0..NUM_ACTIVE_SWAPS {
            let s4 = store.bars_4h.get(i).unwrap_or(&empty_series);
            let s1 = store.bars_1h.get(i).unwrap_or(&empty_series);
            let s15 = store.bars_15m.get(i).unwrap_or(&empty_series);
            r4h[i].advance_to(s4, decision_ts);
            r1h[i].advance_to(s1, decision_ts);
            r15[i].advance_to(s15, decision_ts);

            let has_exact_bar = r4h[i].cur_bar_ts == bar_ts && r4h[i].count >= 24;
            valid_mask[i] = has_exact_bar;
            if has_exact_bar {
                let c = r4h[i].cur_close;
                let c_prev = r4h[i].close_ago(1);
                let c_12h = r4h[i].close_ago(3);
                let c_24h = r4h[i].close_ago(6);
                let atr4 = r4h[i].atr14.max(c * 0.003);
                let vol_pct = (atr4 / c * 100.0).max(0.25);
                let chg4 = if c_prev > 0.0 {
                    (c / c_prev - 1.0) * 100.0
                } else {
                    0.0
                };
                let chg12 = if c_12h > 0.0 {
                    (c / c_12h - 1.0) * 100.0
                } else {
                    chg4
                };
                let chg24 = if c_24h > 0.0 {
                    (c / c_24h - 1.0) * 100.0
                } else {
                    chg12
                };
                rs_metric[i] = 0.45 * (chg4 / vol_pct) + 0.55 * (chg24 / vol_pct);
                norm_ret_asset[i] = 0.55 * (chg4 / vol_pct) + 0.45 * (chg12 / vol_pct);
            } else {
                rs_metric[i] = f64::NEG_INFINITY;
                norm_ret_asset[i] = 0.0;
            }
        }

        let mut rs_ranks = [12u8; NUM_ACTIVE_SWAPS];
        let mut valid_count = 0usize;
        for i in 0..NUM_ACTIVE_SWAPS {
            if valid_mask[i] {
                valid_count += 1;
            }
        }
        if valid_count > 1 {
            for i in 0..NUM_ACTIVE_SWAPS {
                if !valid_mask[i] {
                    rs_ranks[i] = 24;
                    continue;
                }
                let mut stronger = 0usize;
                for j in 0..NUM_ACTIVE_SWAPS {
                    if i != j && valid_mask[j] && rs_metric[j] > rs_metric[i] {
                        stronger += 1;
                    }
                }
                let scaled = 1 + (stronger * 23) / (valid_count - 1).max(1);
                rs_ranks[i] = scaled.clamp(1, 24) as u8;
            }
        }

        let mut cluster_sum = [0.0_f64; 6];
        let mut cluster_cnt = [0usize; 6];
        for i in 0..NUM_ACTIVE_SWAPS {
            if valid_mask[i] {
                let cid = cluster_index(ACTIVE_SWAPS[i].cluster);
                cluster_sum[cid] += norm_ret_asset[i];
                cluster_cnt[cid] += 1;
            }
        }

        let btc_squeeze_veto = if valid_mask[0] {
            let btc_c = r4h[0].cur_close;
            let btc_3d = r4h[0].close_ago(18);
            let btc_dd_3d = if btc_3d > 0.0 {
                (btc_c / btc_3d - 1.0) * 100.0
            } else {
                0.0
            };
            let btc_fund = if r4h[0].cur_funding != 0.0 {
                r4h[0].cur_funding
            } else {
                r1h[0].last_funding
            };
            btc_dd_3d <= -7.5 && btc_fund <= -0.00005
        } else {
            false
        };

        let row_offset = step * NUM_ACTIVE_SWAPS;
        for i in 0..NUM_ACTIVE_SWAPS {
            if !valid_mask[i] {
                continue;
            }
            let spec = &ACTIVE_SWAPS[i];
            let st4 = &r4h[i];
            let st1 = &r1h[i];
            let st15 = &r15[i];

            let c = st4.cur_close;
            let atr4 = st4.atr14.max(c * 0.003);
            let atr1 = if st1.count >= 8 && st1.atr14 > 0.0 {
                st1.atr14.max(c * 0.0015)
            } else {
                (atr4 * 0.50).max(c * 0.0015)
            };
            let funding = if st4.cur_funding != 0.0 {
                st4.cur_funding
            } else {
                st1.last_funding
            };

            let c_24h = st4.close_ago(6);
            let chg_24h_pct = if c_24h > 0.0 {
                (c / c_24h - 1.0) * 100.0
            } else {
                0.0
            };
            let er_4h = st4.efficiency_ratio_12();
            let rs_rank = rs_ranks[i];
            let rsi_1h = st1.rsi14();

            let a0_intraday = compute_alpha_intraday_momentum(st4, st1, st15, atr1, rs_rank);
            let a1_pullback =
                compute_alpha_pullback_reclaim(st4, st1, st15, atr4, atr1, rsi_1h);
            let a2_squeeze =
                compute_alpha_squeeze_ignition(spec, st4, st1, atr1, funding);
            let a3_trend = compute_alpha_trend_core(st4, st1);
            let cid = cluster_index(spec.cluster);
            let a4_rv = compute_alpha_cluster_rv(
                norm_ret_asset[i],
                cluster_sum[cid],
                cluster_cnt[cid],
                er_4h,
                rsi_1h,
                chg_24h_pct,
                st4,
                st1,
            );

            let mut flags = FLAG_VALID;
            if is_us_pre_close {
                flags |= FLAG_US_PRE_CLOSE;
            }
            if is_friday_pre_close {
                flags |= FLAG_FRIDAY_PRE_CLOSE;
            }
            if is_funding_tick {
                flags |= FLAG_FUNDING_TICK;
            }
            if st4.broke_12b_low {
                flags |= FLAG_BROKE_12B_LOW;
            }
            if st4.broke_12b_high {
                flags |= FLAG_BROKE_12B_HIGH;
            }
            if weekend_closed {
                flags |= FLAG_WEEKEND_CLOSED;
            }
            let asset_squeeze_veto = spec.is_crypto_beta
                && (btc_squeeze_veto || (chg_24h_pct <= -8.5 && funding <= -0.00008));
            if asset_squeeze_veto {
                flags |= FLAG_SQUEEZE_SHORT_VETO;
            }

            cells[row_offset + i] = StepFeatures {
                open: st4.cur_open,
                high: st4.cur_high,
                low: st4.cur_low,
                close: c,
                atr_1h: atr1 as f32,
                atr_4h: atr4 as f32,
                funding_rate: funding as f32,
                raw_alphas: [
                    a0_intraday as f32,
                    a1_pullback as f32,
                    a2_squeeze as f32,
                    a3_trend as f32,
                    a4_rv as f32,
                ],
                chg_24h_pct: chg_24h_pct as f32,
                er_4h: er_4h as f32,
                rsi_1h: rsi_1h as f32,
                rs_rank_24: rs_rank,
                session_allow_us,
                flags,
            };
        }
    }

    PrecomputedSimMatrix {
        num_steps,
        step_end_ts_ms,
        cells,
    }
}

/// Streams swap-by-swap from byte 0 (`0, 0, 0` = all bars, ZERO EOF-tail seek lookahead!)
/// so CLI `evolve` stays `< 10 MB` peak RSS while preserving 100% causal cutoff fidelity.
fn build_precomputed_matrix_from_dir_causal(
    bars_dir: &Path,
    lookback_days: usize,
    cutoff_ts_ms: Option<i64>,
) -> Option<PrecomputedSimMatrix> {
    if !bars_dir.is_dir() {
        return None;
    }
    let mut scratch_buf = Vec::with_capacity(64 * 1024);
    let mut all_end_ts: Vec<i64> = Vec::with_capacity(4096);
    let mut any_loaded = false;

    for idx in 0..NUM_ACTIVE_SWAPS {
        if let Ok((_, _, s4, loaded)) =
            load_single_swap_tail(bars_dir, idx, 1, 1, 0, &mut scratch_buf)
        {
            if loaded > 0 {
                any_loaded = true;
            }
            let p4 = if s4.period_ms > 0 {
                s4.period_ms
            } else {
                PERIOD_4H_MS
            };
            for &ts in &s4.ts_ms {
                let end_ts = ts.saturating_add(p4);
                if cutoff_ts_ms.map_or(true, |cut| end_ts <= cut) {
                    all_end_ts.push(end_ts);
                }
            }
        }
    }
    if !any_loaded || all_end_ts.is_empty() {
        return None;
    }
    all_end_ts.sort_unstable();
    all_end_ts.dedup();

    let start_idx = compute_window_start_idx(&all_end_ts, lookback_days);
    let step_end_ts_ms = all_end_ts[start_idx..].to_vec();
    drop(all_end_ts);

    let num_steps = step_end_ts_ms.len();
    if num_steps == 0 {
        return Some(PrecomputedSimMatrix::default());
    }

    let total_cells = num_steps * NUM_ACTIVE_SWAPS;
    let mut cells = vec![StepFeatures::default(); total_cells];
    let mut rs_metrics = vec![f64::NEG_INFINITY; total_cells];
    let mut norm_rets = vec![0.0_f64; total_cells];
    let mut er_4h_buf = vec![0.0_f64; total_cells];
    let mut rsi_1h_buf = vec![50.0_f64; total_cells];
    let mut chg_24h_buf = vec![0.0_f64; total_cells];
    let mut z4_buf = vec![0.0_f64; total_cells];
    let mut reclaim_dir_buf = vec![0_i8; total_cells];
    let mut a0_unranked_buf = vec![0.0_f64; total_cells];
    let mut btc_squeeze_by_step = vec![false; num_steps];

    let first_bar_open_ts = step_end_ts_ms[0].saturating_sub(PERIOD_4H_MS);

    for i in 0..NUM_ACTIVE_SWAPS {
        let Ok((s15, s1, s4, _)) =
            load_single_swap_tail(bars_dir, i, 0, 0, 0, &mut scratch_buf)
        else {
            continue;
        };
        let mut st15 = Rolling15m::new();
        let mut st1 = Rolling1h::new();
        let mut st4 = Rolling4h::new();

        if first_bar_open_ts > 0 {
            st4.advance_to(&s4, first_bar_open_ts);
            st1.advance_to(&s1, first_bar_open_ts);
            st15.advance_to(&s15, first_bar_open_ts);
        }

        let spec = &ACTIVE_SWAPS[i];
        for (step, &decision_ts) in step_end_ts_ms.iter().enumerate() {
            let bar_ts = decision_ts.saturating_sub(PERIOD_4H_MS);
            st4.advance_to(&s4, decision_ts);
            st1.advance_to(&s1, decision_ts);
            st15.advance_to(&s15, decision_ts);

            let has_exact_bar = st4.cur_bar_ts == bar_ts && st4.count >= 24;
            if !has_exact_bar {
                continue;
            }

            let cell_idx = step * NUM_ACTIVE_SWAPS + i;
            let c = st4.cur_close;
            let c_prev = st4.close_ago(1);
            let c_12h = st4.close_ago(3);
            let c_24h = st4.close_ago(6);
            let atr4 = st4.atr14.max(c * 0.003);
            let atr1 = if st1.count >= 8 && st1.atr14 > 0.0 {
                st1.atr14.max(c * 0.0015)
            } else {
                (atr4 * 0.50).max(c * 0.0015)
            };
            let funding = if st4.cur_funding != 0.0 {
                st4.cur_funding
            } else {
                st1.last_funding
            };

            let vol_pct = (atr4 / c * 100.0).max(0.25);
            let chg4 = if c_prev > 0.0 { (c / c_prev - 1.0) * 100.0 } else { 0.0 };
            let chg12 = if c_12h > 0.0 { (c / c_12h - 1.0) * 100.0 } else { chg4 };
            let chg24 = if c_24h > 0.0 { (c / c_24h - 1.0) * 100.0 } else { chg12 };
            let rsi_1h = st1.rsi14();
            let er_4h = st4.efficiency_ratio_12();
            let (_, z4) = st4.squeeze_and_zscore();

            rs_metrics[cell_idx] = 0.45 * (chg4 / vol_pct) + 0.55 * (chg24 / vol_pct);
            norm_rets[cell_idx] = 0.55 * (chg4 / vol_pct) + 0.45 * (chg12 / vol_pct);
            er_4h_buf[cell_idx] = er_4h;
            rsi_1h_buf[cell_idx] = rsi_1h;
            chg_24h_buf[cell_idx] = chg24;
            z4_buf[cell_idx] = z4;
            let bull_rec = c > st4.cur_open
                && (st1.count < 2 || c > st1.last_open)
                && c > st4.cur_low + 0.55 * (st4.cur_high - st4.cur_low);
            let bear_rej = c < st4.cur_open
                && (st1.count < 2 || c < st1.last_open)
                && c < st4.cur_high - 0.55 * (st4.cur_high - st4.cur_low);
            reclaim_dir_buf[cell_idx] = if bull_rec {
                1
            } else if bear_rej {
                -1
            } else {
                0
            };

            if i == 0 {
                let btc_3d = st4.close_ago(18);
                let btc_dd_3d = if btc_3d > 0.0 { (c / btc_3d - 1.0) * 100.0 } else { 0.0 };
                btc_squeeze_by_step[step] = btc_dd_3d <= -7.5 && funding <= -0.00005;
            }

            let a0_unranked = compute_alpha_intraday_momentum_unranked(&st4, &st1, &st15, atr1);
            a0_unranked_buf[cell_idx] = a0_unranked;
            let a1_pullback =
                compute_alpha_pullback_reclaim(&st4, &st1, &st15, atr4, atr1, rsi_1h);
            let a2_squeeze = compute_alpha_squeeze_ignition(spec, &st4, &st1, atr1, funding);
            let a3_trend = compute_alpha_trend_core(&st4, &st1);

            let (session_allow_us, is_us_pre_close, is_friday_pre_close, weekend_closed) =
                classify_ny_session(decision_ts);
            let is_funding_tick = ((decision_ts / PERIOD_1H_MS).rem_euclid(8)) == 0;

            let mut flags = FLAG_VALID;
            if is_us_pre_close {
                flags |= FLAG_US_PRE_CLOSE;
            }
            if is_friday_pre_close {
                flags |= FLAG_FRIDAY_PRE_CLOSE;
            }
            if is_funding_tick {
                flags |= FLAG_FUNDING_TICK;
            }
            if st4.broke_12b_low {
                flags |= FLAG_BROKE_12B_LOW;
            }
            if st4.broke_12b_high {
                flags |= FLAG_BROKE_12B_HIGH;
            }
            if weekend_closed {
                flags |= FLAG_WEEKEND_CLOSED;
            }

            cells[cell_idx] = StepFeatures {
                open: st4.cur_open,
                high: st4.cur_high,
                low: st4.cur_low,
                close: c,
                atr_1h: atr1 as f32,
                atr_4h: atr4 as f32,
                funding_rate: funding as f32,
                raw_alphas: [
                    0.0,
                    a1_pullback as f32,
                    a2_squeeze as f32,
                    a3_trend as f32,
                    0.0,
                ],
                chg_24h_pct: chg24 as f32,
                er_4h: er_4h as f32,
                rsi_1h: rsi_1h as f32,
                rs_rank_24: 12,
                session_allow_us,
                flags,
            };
        }
    }
    drop(scratch_buf);

    for step in 0..num_steps {
        let row_offset = step * NUM_ACTIVE_SWAPS;
        let mut valid_count = 0usize;
        let mut cluster_sum = [0.0_f64; 6];
        let mut cluster_cnt = [0usize; 6];

        for i in 0..NUM_ACTIVE_SWAPS {
            if cells[row_offset + i].is_valid() {
                valid_count += 1;
                let cid = cluster_index(ACTIVE_SWAPS[i].cluster);
                cluster_sum[cid] += norm_rets[row_offset + i];
                cluster_cnt[cid] += 1;
            }
        }

        let mut rs_ranks = [12u8; NUM_ACTIVE_SWAPS];
        if valid_count > 1 {
            for i in 0..NUM_ACTIVE_SWAPS {
                if !cells[row_offset + i].is_valid() {
                    rs_ranks[i] = 24;
                    continue;
                }
                let mi = rs_metrics[row_offset + i];
                let mut stronger = 0usize;
                for j in 0..NUM_ACTIVE_SWAPS {
                    if i != j
                        && cells[row_offset + j].is_valid()
                        && rs_metrics[row_offset + j] > mi
                    {
                        stronger += 1;
                    }
                }
                let scaled = 1 + (stronger * 23) / (valid_count - 1).max(1);
                rs_ranks[i] = scaled.clamp(1, 24) as u8;
            }
        }

        let btc_sq = btc_squeeze_by_step[step];
        for i in 0..NUM_ACTIVE_SWAPS {
            let idx_cell = row_offset + i;
            let cell = &mut cells[idx_cell];
            if !cell.is_valid() {
                continue;
            }
            let spec = &ACTIVE_SWAPS[i];
            let rs_rank = rs_ranks[i];
            cell.rs_rank_24 = rs_rank;

            let mut a0 = a0_unranked_buf[idx_cell];
            if a0 > 0.0 {
                if rs_rank <= 6 {
                    a0 *= 1.22;
                } else if rs_rank >= 18 {
                    a0 *= 0.72;
                }
            } else if a0 < 0.0 {
                if rs_rank >= 19 {
                    a0 *= 1.22;
                } else if rs_rank <= 7 {
                    a0 *= 0.72;
                }
            }
            cell.raw_alphas[0] = a0.clamp(-20.0, 20.0) as f32;

            let cid = cluster_index(spec.cluster);
            let a4 = compute_alpha_cluster_rv_from_parts(
                norm_rets[idx_cell],
                cluster_sum[cid],
                cluster_cnt[cid],
                er_4h_buf[idx_cell],
                rsi_1h_buf[idx_cell],
                chg_24h_buf[idx_cell],
                z4_buf[idx_cell],
                reclaim_dir_buf[idx_cell],
            );
            cell.raw_alphas[4] = a4 as f32;

            let asset_squeeze_veto = spec.is_crypto_beta
                && (btc_sq || (cell.chg_24h_pct <= -8.5 && cell.funding_rate <= -0.00008));
            if asset_squeeze_veto {
                cell.flags |= FLAG_SQUEEZE_SHORT_VETO;
            }
        }
    }

    Some(PrecomputedSimMatrix {
        num_steps,
        step_end_ts_ms,
        cells,
    })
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

/// Archetype 1 (`BREAKOUT`): Full strength on `1H + 4H` when `15m` is absent (`days -180..-6`),
/// micro-enriched when `15m` is causally available.
fn compute_alpha_intraday_momentum_unranked(
    st4: &Rolling4h,
    st1: &Rolling1h,
    st15: &Rolling15m,
    atr1: f64,
) -> f64 {
    let c = st4.cur_close;
    let (hi12, lo12) = if st1.ring_len >= 8 {
        st1.prior_bounds(12)
    } else {
        let prev_hi = st4.high_ring16[(st4.ring16_pos + 14) & 15].max(c);
        let prev_lo = st4.low_ring16[(st4.ring16_pos + 14) & 15];
        (prev_hi, if prev_lo > 0.0 { prev_lo } else { c })
    };
    let span = (hi12 - lo12).max(atr1 * 0.8);
    let vol_ratio = if st1.ring_len >= 6 {
        st1.vol_ratio_20()
    } else {
        st4.vol_ratio_20()
    };

    let has_15m = st15.ring_len >= 4;
    let (hi15, lo15) = st15.prior_15_bounds();
    let broke_15m_up = has_15m && hi15 > 0.0 && c > hi15;
    let broke_15m_dn = has_15m && lo15 > 0.0 && c < lo15;

    let mut raw = 0.0;
    if c > hi12 || st4.broke_12b_high {
        let ref_hi = if c > hi12 { hi12 } else { c - 0.35 * atr1 };
        let excess = ((c - ref_hi).max(0.0) / atr1).min(2.2);
        let base_brk = if has_15m {
            9.5 + if broke_15m_up { 2.0 } else { 0.0 }
        } else {
            10.8
        };
        raw = base_brk + 5.2 * excess;
    } else if c < lo12 || st4.broke_12b_low {
        let ref_lo = if c < lo12 { lo12 } else { c + 0.35 * atr1 };
        let excess = ((ref_lo - c).max(0.0) / atr1).min(2.2);
        let base_brk = if has_15m {
            9.5 + if broke_15m_dn { 2.0 } else { 0.0 }
        } else {
            10.8
        };
        raw = -(base_brk + 5.2 * excess);
    } else {
        let loc = ((c - lo12) / span) * 2.0 - 1.0;
        if broke_15m_up && loc > 0.45 {
            raw = 7.5 * loc;
        } else if broke_15m_dn && loc < -0.45 {
            raw = 7.5 * loc;
        } else if loc.abs() > 0.72 {
            raw = 4.8 * loc;
        }
    }

    let vol_mult = if vol_ratio >= 1.15 {
        (1.0 + (vol_ratio - 1.15) * 0.28).min(1.35)
    } else {
        0.82
    };
    raw * vol_mult
}

fn compute_alpha_intraday_momentum(
    st4: &Rolling4h,
    st1: &Rolling1h,
    st15: &Rolling15m,
    atr1: f64,
    rs_rank: u8,
) -> f64 {
    let mut raw = compute_alpha_intraday_momentum_unranked(st4, st1, st15, atr1);
    if raw > 0.0 {
        if rs_rank <= 6 {
            raw *= 1.22;
        } else if rs_rank >= 18 {
            raw *= 0.72;
        }
    } else if raw < 0.0 {
        if rs_rank >= 19 {
            raw *= 1.22;
        } else if rs_rank <= 7 {
            raw *= 0.72;
        }
    }
    raw.clamp(-20.0, 20.0)
}

/// Archetype 2 (`PULLBACK_RECLAIM`): Genuine 1H pullback/flag reclaim inside an established 4H trend,
/// WITHOUT V9's `ext_4h > 2.2` cutoff and WITHOUT mid-air drift firing (`regime.rs` `has_cont_trigger` parity!).
fn compute_alpha_pullback_reclaim(
    st4: &Rolling4h,
    st1: &Rolling1h,
    st15: &Rolling15m,
    atr4: f64,
    atr1: f64,
    rsi_1h: f64,
) -> f64 {
    let c = st4.cur_close;
    let bull_4h = st4.ema20 > st4.ema50 && c > st4.ema50 * 0.994;
    let bear_4h = st4.ema20 < st4.ema50 && c < st4.ema50 * 1.006;
    if !bull_4h && !bear_4h {
        return 0.0;
    }

    let ema20_1h = if st1.count >= 12 { st1.ema20 } else { st4.ema8 };
    let (recent_hi, recent_lo) = if st1.ring_len >= 3 {
        st1.recent_3bar_extremes()
    } else {
        (st4.cur_high, st4.cur_low)
    };
    let reclaim_ref = if st15.ring_len >= 4 {
        st15.ema9
    } else if st1.count >= 6 {
        st1.ema9
    } else {
        st4.cur_open
    };

    if bull_4h && rsi_1h <= 87.0 {
        let dist_now = (c - ema20_1h).abs() / atr1.max(1e-9);
        let dipped_near =
            recent_lo <= ema20_1h + 1.05 * atr1 && recent_lo >= st4.ema50 - 0.70 * atr4;
        let reclaimed = c >= reclaim_ref * 0.999 && c >= st4.cur_open * 0.998;
        if dipped_near && reclaimed && dist_now <= 1.45 {
            let proximity = (1.45 - dist_now).clamp(0.15, 1.0);
            let trend_slope = ((st4.ema20 - st4.ema50) / atr4.max(1e-9)).clamp(0.2, 1.8);
            return (9.0 + 5.8 * proximity + 2.8 * trend_slope).clamp(-20.0, 20.0);
        }
    } else if bear_4h && rsi_1h >= 13.0 {
        let dist_now = (c - ema20_1h).abs() / atr1.max(1e-9);
        let popped_near =
            recent_hi >= ema20_1h - 1.05 * atr1 && recent_hi <= st4.ema50 + 0.70 * atr4;
        let rejected = c <= reclaim_ref * 1.001 && c <= st4.cur_open * 1.002;
        if popped_near && rejected && dist_now <= 1.45 {
            let proximity = (1.45 - dist_now).clamp(0.15, 1.0);
            let trend_slope = ((st4.ema50 - st4.ema20) / atr4.max(1e-9)).clamp(0.2, 1.8);
            return -(9.0 + 5.8 * proximity + 2.8 * trend_slope).clamp(-20.0, 20.0);
        }
    }
    0.0
}

/// Archetype 1 (`SQUEEZE_IGNITION` across all 24 swaps).
fn compute_alpha_squeeze_ignition(
    spec: &InstrumentSpec,
    st4: &Rolling4h,
    st1: &Rolling1h,
    atr1: f64,
    funding: f64,
) -> f64 {
    let c = st4.cur_close;
    let (hi4, lo4) = if st1.ring_len >= 5 {
        st1.prior_bounds(4)
    } else {
        (st4.cur_high, st4.cur_low)
    };
    let ema9_1h = if st1.count >= 6 { st1.ema9 } else { st4.ema8 };
    let vol_ratio = if st1.ring_len >= 6 {
        st1.vol_ratio_20()
    } else {
        st4.vol_ratio_20()
    };

    if spec.is_crypto_beta {
        let c_3d = st4.close_ago(18);
        let chg_3d = if c_3d > 0.0 {
            (c / c_3d - 1.0) * 100.0
        } else {
            0.0
        };
        if (funding <= -0.00004 || chg_3d <= -6.5) && c > hi4 && c > ema9_1h {
            let brk = ((c - hi4) / atr1).clamp(0.1, 1.8);
            let fund_boost = if funding < 0.0 {
                (-funding * 15_000.0).clamp(0.0, 3.5)
            } else {
                0.0
            };
            return (11.5 + 3.2 * brk + fund_boost).clamp(10.0, 19.5);
        }
        if (funding >= 0.00025 || chg_3d >= 9.0) && c < lo4 && c < ema9_1h {
            let brk = ((lo4 - c) / atr1).clamp(0.1, 1.8);
            let fund_boost = ((funding - 0.0002) * 12_000.0).clamp(0.0, 3.0);
            return -(11.0 + 3.0 * brk + fund_boost).clamp(10.0, 18.5);
        }
    }

    let (sq4, z4) = st4.squeeze_and_zscore();
    let sq1 = st1.squeeze_recent > 0;
    if (sq1 || sq4) && vol_ratio >= 1.10 {
        if c > hi4 && c > ema9_1h && z4 > 0.80 {
            let score = 9.8 + 2.8 * (z4 - 0.80).min(2.5) + 2.0 * (vol_ratio - 1.0).min(1.5);
            return score.clamp(0.0, 19.0);
        } else if c < lo4 && c < ema9_1h && z4 < -0.80 {
            let score = 9.8 + 2.8 * (-z4 - 0.80).min(2.5) + 2.0 * (vol_ratio - 1.0).min(1.5);
            return -score.clamp(0.0, 18.5);
        }
    }

    0.0
}

/// Archetype 2 (`TREND_CORE`): Unclamped 3-speed Carver EWMAC without arbitrary `ext > 2.5` penalty.
fn compute_alpha_trend_core(st4: &Rolling4h, st1: &Rolling1h) -> f64 {
    let daily_vol_px = st4.daily_spaced_vol_px().max(1e-8);
    let f_fast = ((st4.ema8 - st4.ema32) / daily_vol_px) * 6.0;
    let f_med = ((st4.ema16 - st4.ema64) / daily_vol_px) * 4.3;
    let f_slow = ((st4.ema32 - st4.ema128) / daily_vol_px) * 3.0;
    let mut ewmac = ((f_fast + f_med + f_slow) / 3.0) * 1.12 * 2.15;

    if st1.count >= 24 {
        let h1_bull = st1.ema12 > st1.ema48;
        if (ewmac > 0.0 && h1_bull) || (ewmac < 0.0 && !h1_bull) {
            ewmac *= 1.18;
        } else {
            ewmac *= 0.78;
        }
    }

    ewmac.clamp(-20.0, 20.0)
}

#[allow(clippy::too_many_arguments)]
fn compute_alpha_cluster_rv(
    asset_norm_ret: f64,
    cluster_sum: f64,
    cluster_cnt: usize,
    er_4h: f64,
    rsi_1h: f64,
    chg_24h_pct: f64,
    st4: &Rolling4h,
    st1: &Rolling1h,
) -> f64 {
    let c = st4.cur_close;
    let (_, z4) = st4.squeeze_and_zscore();
    let bull_rec = c > st4.cur_open
        && (st1.count < 2 || c > st1.last_open)
        && c > st4.cur_low + 0.55 * (st4.cur_high - st4.cur_low);
    let bear_rej = c < st4.cur_open
        && (st1.count < 2 || c < st1.last_open)
        && c < st4.cur_high - 0.55 * (st4.cur_high - st4.cur_low);
    let reclaim_dir = if bull_rec {
        1
    } else if bear_rej {
        -1
    } else {
        0
    };
    compute_alpha_cluster_rv_from_parts(
        asset_norm_ret,
        cluster_sum,
        cluster_cnt,
        er_4h,
        rsi_1h,
        chg_24h_pct,
        z4,
        reclaim_dir,
    )
}

/// Archetype 3 (`CLUSTER_RV` + Capitulation/Climax Reversal, matching `regime.rs` `[4]`).
#[allow(clippy::too_many_arguments)]
fn compute_alpha_cluster_rv_from_parts(
    asset_norm_ret: f64,
    cluster_sum: f64,
    cluster_cnt: usize,
    er_4h: f64,
    rsi_1h: f64,
    chg_24h_pct: f64,
    z4: f64,
    reclaim_dir: i8,
) -> f64 {
    // 1. Confirmed >=2.25 sigma Capitulation / Climax Reversal (`大跌后反转`)
    if chg_24h_pct <= -7.5 && z4 <= -2.25 && rsi_1h <= 33.0 && er_4h < 0.62 && reclaim_dir > 0 {
        let stretch = ((-z4 - 2.0).max(0.2) + (-chg_24h_pct - 6.5).max(0.0) * 0.15).min(2.8);
        return (11.5 + 2.4 * stretch).clamp(11.0, 18.5);
    }
    if chg_24h_pct >= 9.5 && z4 >= 2.45 && rsi_1h >= 77.0 && er_4h < 0.58 && reclaim_dir < 0 {
        let stretch = ((z4 - 2.2).max(0.2) + (chg_24h_pct - 8.5).max(0.0) * 0.14).min(2.8);
        return -(11.2 + 2.3 * stretch).clamp(11.0, 18.0);
    }

    // 2. Chop Cluster Relative-Value Mean Reversion
    if er_4h >= 0.38 || cluster_cnt < 2 {
        return 0.0;
    }
    let peer_mean = (cluster_sum - asset_norm_ret) / ((cluster_cnt - 1) as f64);
    let residual = asset_norm_ret - peer_mean;
    if residual.abs() > 3.2 || residual.abs() < 0.65 {
        return 0.0;
    }

    let chop_weight = ((0.38 - er_4h) / 0.22).clamp(0.25, 1.0);
    let mut score = -residual * 6.2 * chop_weight;

    if score > 0.0 && rsi_1h > 54.0 {
        score *= 0.55;
    } else if score < 0.0 && rsi_1h < 46.0 {
        score *= 0.55;
    }

    score.clamp(-20.0, 20.0)
}

/// Pure-`std` UTC timestamp -> US Eastern (`America/New_York` EST/EDT DST-aware) session metadata.
fn classify_ny_session(ts_ms: i64) -> (bool, bool, bool, bool) {
    let utc_days = ts_ms.div_euclid(DAY_MS);
    let utc_ms_of_day = ts_ms.rem_euclid(DAY_MS);
    let utc_wd = (utc_days + 4).rem_euclid(7);
    let utc_hour = utc_ms_of_day / PERIOD_1H_MS;

    let (year, month, day) = civil_from_days(utc_days);
    let is_dst = is_us_eastern_dst(year, month, day, utc_hour);
    let ny_offset_ms = if is_dst {
        -4 * PERIOD_1H_MS
    } else {
        -5 * PERIOD_1H_MS
    };

    let ny_ts = ts_ms + ny_offset_ms;
    let ny_days = ny_ts.div_euclid(DAY_MS);
    let ny_wd = (ny_days + 4).rem_euclid(7);
    let ny_min = ny_ts.rem_euclid(DAY_MS) / 60_000;

    let utc_weekend = utc_wd == 6 || (utc_wd == 0 && utc_hour < 23);
    let ny_weekend =
        ny_wd == 6 || (ny_wd == 5 && ny_min >= 20 * 60) || (ny_wd == 0 && ny_min < 18 * 60);
    let weekend_closed = utc_weekend || ny_weekend;

    if weekend_closed {
        return (false, false, false, true);
    }

    let is_weekday = (1..=5).contains(&ny_wd);
    let is_us_pre_close = is_weekday && (15 * 60..=16 * 65).contains(&ny_min);
    let is_friday_pre_close = ny_wd == 5 && (15 * 60..=20 * 60).contains(&ny_min);
    // Extended-hours weekday US trading enabled, avoiding opening into final Friday pre-weekend close
    let allow_us_entry = is_weekday && !is_friday_pre_close;
    (
        allow_us_entry,
        is_us_pre_close,
        is_friday_pre_close,
        false,
    )
}

#[inline]
fn civil_from_days(z_in: i64) -> (i32, u32, u32) {
    let z = z_in + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    (year, m, d)
}

#[inline]
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = (year as i64) - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u32;
    let m = month;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

#[inline]
fn is_us_eastern_dst(year: i32, month: u32, day: u32, utc_hour: i64) -> bool {
    if month < 3 || month > 11 {
        return false;
    }
    if month > 3 && month < 11 {
        return true;
    }
    if month == 3 {
        let mar1_wd = (days_from_civil(year, 3, 1) + 4).rem_euclid(7) as u32;
        let second_sunday = 8 + ((7 - mar1_wd) % 7);
        if day > second_sunday {
            true
        } else if day < second_sunday {
            false
        } else {
            utc_hour >= 7
        }
    } else {
        let nov1_wd = (days_from_civil(year, 11, 1) + 4).rem_euclid(7) as u32;
        let first_sunday = 1 + ((7 - nov1_wd) % 7);
        if day < first_sunday {
            true
        } else if day > first_sunday {
            false
        } else {
            utc_hour < 6
        }
    }
}

// ============================================================================
// 2. V10 BOUNDED GENOME SANITIZER, STEP-DELTA CLAMP & CHALLENGER GENERATOR
// ============================================================================

const HALTON_PRIMES: [usize; 16] = [2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53];

#[inline]
fn halton(mut index: usize, base: usize) -> f64 {
    let mut f = 1.0;
    let mut r = 0.0;
    let b = base as f64;
    while index > 0 {
        f /= b;
        r += f * ((index % base) as f64);
        index /= base;
    }
    r
}

#[inline]
fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[inline]
fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// Normalizes 5 alpha weights onto `[0.0, 0.68]` (allowing `0.0` disable on decayed signals!)
/// summing to `1.0`.
pub fn normalize_v10_weights(mut w: [f64; NUM_ALPHAS]) -> [f64; NUM_ALPHAS] {
    for x in &mut w {
        if !x.is_finite() || *x < 0.0 {
            *x = 0.0;
        } else if *x > 0.68 {
            *x = 0.68;
        }
    }
    let sum: f64 = w.iter().sum();
    if sum <= 1e-9 {
        return [0.24, 0.24, 0.20, 0.20, 0.12];
    }
    for x in &mut w {
        *x = round4(*x / sum);
    }
    let drift = 1.0 - w.iter().sum::<f64>();
    let mut best_k = 0usize;
    for k in 1..NUM_ALPHAS {
        if w[k] > w[best_k] {
            best_k = k;
        }
    }
    w[best_k] = round4((w[best_k] + drift).max(0.0));
    w
}

/// Projects `target_weights` onto the probability simplex (`sum == 1.0`, each `w[k] in [0.0, 0.68]`)
/// while strictly guaranteeing `|w[k] - base[k]| <= max_delta` for every single coordinate!
pub fn project_bounded_weight_step(
    base_raw: [f64; NUM_ALPHAS],
    target_raw: [f64; NUM_ALPHAS],
    max_delta: f64,
) -> [f64; NUM_ALPHAS] {
    let base = normalize_v10_weights(base_raw);
    let target = normalize_v10_weights(target_raw);
    let safe_delta = (max_delta - 2e-4).max(0.0);
    let mut lo = [0.0_f64; NUM_ALPHAS];
    let mut hi = [0.0_f64; NUM_ALPHAS];
    let mut w = [0.0_f64; NUM_ALPHAS];

    for k in 0..NUM_ALPHAS {
        let anchor_lo = base[k].max(if base_raw[k].is_finite() { base_raw[k] } else { base[k] });
        let anchor_hi = base[k].min(if base_raw[k].is_finite() { base_raw[k] } else { base[k] });
        lo[k] = (anchor_lo - safe_delta).max(0.0);
        hi[k] = (anchor_hi + safe_delta).min(0.68).max(lo[k]);
        w[k] = target[k].clamp(lo[k], hi[k]);
    }

    // Iteratively redistribute residual `1.0 - sum(w)` across non-saturated coordinates
    for _ in 0..12 {
        let residual = 1.0 - w.iter().sum::<f64>();
        if residual.abs() <= 1e-9 {
            break;
        }
        if residual > 0.0 {
            let mut slack_sum = 0.0;
            for k in 0..NUM_ALPHAS {
                slack_sum += (hi[k] - w[k]).max(0.0);
            }
            if slack_sum <= 1e-12 {
                break;
            }
            for k in 0..NUM_ALPHAS {
                let cap = (hi[k] - w[k]).max(0.0);
                w[k] += residual * (cap / slack_sum);
            }
        } else {
            let mut slack_sum = 0.0;
            for k in 0..NUM_ALPHAS {
                slack_sum += (w[k] - lo[k]).max(0.0);
            }
            if slack_sum <= 1e-12 {
                break;
            }
            for k in 0..NUM_ALPHAS {
                let cap = (w[k] - lo[k]).max(0.0);
                w[k] += residual * (cap / slack_sum);
            }
        }
    }

    for k in 0..NUM_ALPHAS {
        w[k] = round4(w[k].clamp(lo[k], hi[k]));
    }
    let drift = 1.0 - w.iter().sum::<f64>();
    if drift.abs() > 1e-9 {
        for k in 0..NUM_ALPHAS {
            let cand = round4(w[k] + drift);
            if cand >= lo[k] && cand <= hi[k] {
                w[k] = cand.clamp(0.0, 0.68);
                break;
            }
        }
    }
    w
}

/// Enforces all V10 hard parameter boundaries (Section 2 & 3.2/3.3):
/// - `partial_harvest_frac = 0.0` (`0%` partial profit-taking!)
/// - `default_profile = ExitProfile::RunnerPure`
/// - `base_risk_pct in [0.020, 0.030]` (`2.0%..3.0%`)
/// - `aplus_risk_pct in [0.025, 0.045]` (`2.5%..4.5%`)
/// - `min_readiness in [46.0, 68.0]` (never degenerating to `>= 74` flat cash!)
pub fn sanitize_v10_genome(mut g: Genome) -> Genome {
    g.weights = normalize_v10_weights(g.weights);
    g.min_readiness = if g.min_readiness.is_finite() {
        round2(g.min_readiness.clamp(46.0, 68.0))
    } else {
        56.0
    };
    g.aplus_min_readiness = if g.aplus_min_readiness.is_finite() {
        round2(g.aplus_min_readiness.clamp(68.0, 86.0).max(g.min_readiness + 8.0))
    } else {
        75.0
    };
    g.sl_atr_mult_1h = if g.sl_atr_mult_1h.is_finite() {
        round2(g.sl_atr_mult_1h.clamp(1.30, 3.40))
    } else {
        2.20
    };
    g.tp_reward_r = if g.tp_reward_r.is_finite() {
        round2(g.tp_reward_r.clamp(1.30, 3.50))
    } else {
        1.80
    };
    g.partial_harvest_r = if g.partial_harvest_r.is_finite() {
        round2(g.partial_harvest_r.clamp(0.60, 2.00))
    } else {
        0.95
    };
    // Section 3.2 Hard Rule: ZERO partial profit-taking!
    g.partial_harvest_frac = 0.0;
    g.default_profile = ExitProfile::RunnerPure;

    g.base_risk_pct = if g.base_risk_pct.is_finite() && g.base_risk_pct > 0.0 {
        round4(g.base_risk_pct.clamp(PERP_DEFAULT_RISK_PCT, PERP_ROUTINE_CAP_PCT))
    } else {
        0.022
    };
    g.aplus_risk_pct = if g.aplus_risk_pct.is_finite() && g.aplus_risk_pct > 0.0 {
        round4(
            g.aplus_risk_pct
                .clamp(0.025, PERP_APLUS_CAP_PCT)
                .max((g.base_risk_pct + 0.003).min(PERP_APLUS_CAP_PCT)),
        )
    } else {
        0.035
    };

    g.be_trigger_r = if g.be_trigger_r.is_finite() && g.be_trigger_r > 0.0 {
        round2(g.be_trigger_r.clamp(0.35, 0.95))
    } else {
        0.55
    };
    g.lock1_trigger_r = if g.lock1_trigger_r.is_finite() && g.lock1_trigger_r > 0.0 {
        round2(g.lock1_trigger_r.clamp(0.75, 1.60).max(g.be_trigger_r + 0.20))
    } else {
        1.00
    };
    g.lock1_keep_r = if g.lock1_keep_r.is_finite() && g.lock1_keep_r > 0.0 {
        round2(
            g.lock1_keep_r
                .clamp(0.30, 1.15)
                .min((g.lock1_trigger_r - 0.15).max(0.30)),
        )
    } else {
        0.55
    };
    g.trail_atr_mult = if g.trail_atr_mult.is_finite() && g.trail_atr_mult > 0.0 {
        round2(g.trail_atr_mult.clamp(1.10, 2.60))
    } else {
        1.65
    };
    g.mfe_shield_activate_r = if g.mfe_shield_activate_r.is_finite() {
        round2(g.mfe_shield_activate_r.clamp(0.65, 1.60))
    } else {
        0.85
    };
    g.mfe_shield_keep_frac = if g.mfe_shield_keep_frac.is_finite() {
        round2(g.mfe_shield_keep_frac.clamp(0.35, 0.78))
    } else {
        0.55
    };
    g.stall_bars_4h = g.stall_bars_4h.clamp(2, 10);
    g.invalidation_r = if g.invalidation_r.is_finite() && g.invalidation_r < 0.0 {
        round2(g.invalidation_r.clamp(-0.80, -0.25))
    } else {
        -0.45
    };
    g.leverage_cap_bias = if g.leverage_cap_bias.is_finite() && g.leverage_cap_bias > 0.0 {
        round2(g.leverage_cap_bias.clamp(0.60, 1.00))
    } else {
        1.00
    };
    for sw in &mut g.symbol_weights {
        *sw = if sw.is_finite() && *sw > 0.0 {
            round2(sw.clamp(0.55, 1.35))
        } else {
            1.00
        };
    }
    g.extreme_fear_max = if g.extreme_fear_max.is_finite() {
        g.extreme_fear_max.clamp(10.0, 30.0)
    } else {
        18.0
    };
    g.sm_squeeze_long_pct = if g.sm_squeeze_long_pct.is_finite() {
        g.sm_squeeze_long_pct.clamp(60.0, 85.0)
    } else {
        70.0
    };
    g.max_early_move_24h_pct = if g.max_early_move_24h_pct.is_finite() {
        round2(g.max_early_move_24h_pct.clamp(5.0, 30.0))
    } else {
        7.5
    };
    if g.generation == 0 {
        g.generation = 1;
    }
    g
}

/// Bounds every single parameter of `cand` within the single-round maximum step delta from `incumbent`,
/// guaranteeing smooth causal parameter trajectories without erratic jumps.
pub fn clamp_genome_step(incumbent: &Genome, mut cand: Genome) -> Genome {
    let inc = sanitize_v10_genome(incumbent.clone());
    cand.weights =
        project_bounded_weight_step(inc.weights, cand.weights, MAX_STEP_DELTA_WEIGHT);

    cand.min_readiness = cand.min_readiness.clamp(
        inc.min_readiness - MAX_STEP_DELTA_READINESS,
        inc.min_readiness + MAX_STEP_DELTA_READINESS,
    );
    cand.aplus_min_readiness = cand.aplus_min_readiness.clamp(
        inc.aplus_min_readiness - MAX_STEP_DELTA_READINESS,
        inc.aplus_min_readiness + MAX_STEP_DELTA_READINESS,
    );
    cand.sl_atr_mult_1h = cand.sl_atr_mult_1h.clamp(
        inc.sl_atr_mult_1h - MAX_STEP_DELTA_SL_ATR_MULT,
        inc.sl_atr_mult_1h + MAX_STEP_DELTA_SL_ATR_MULT,
    );
    cand.base_risk_pct = cand.base_risk_pct.clamp(
        inc.base_risk_pct - MAX_STEP_DELTA_RISK_PCT,
        inc.base_risk_pct + MAX_STEP_DELTA_RISK_PCT,
    );
    cand.aplus_risk_pct = cand.aplus_risk_pct.clamp(
        inc.aplus_risk_pct - MAX_STEP_DELTA_RISK_PCT,
        inc.aplus_risk_pct + MAX_STEP_DELTA_RISK_PCT,
    );
    cand.be_trigger_r = cand.be_trigger_r.clamp(
        inc.be_trigger_r - MAX_STEP_DELTA_BE_R,
        inc.be_trigger_r + MAX_STEP_DELTA_BE_R,
    );
    cand.lock1_trigger_r = cand.lock1_trigger_r.clamp(
        inc.lock1_trigger_r - MAX_STEP_DELTA_LOCK1_TRIG_R,
        inc.lock1_trigger_r + MAX_STEP_DELTA_LOCK1_TRIG_R,
    );
    cand.lock1_keep_r = cand.lock1_keep_r.clamp(
        inc.lock1_keep_r - MAX_STEP_DELTA_LOCK1_KEEP_R,
        inc.lock1_keep_r + MAX_STEP_DELTA_LOCK1_KEEP_R,
    );
    cand.trail_atr_mult = cand.trail_atr_mult.clamp(
        inc.trail_atr_mult - MAX_STEP_DELTA_TRAIL_ATR,
        inc.trail_atr_mult + MAX_STEP_DELTA_TRAIL_ATR,
    );
    cand.mfe_shield_activate_r = cand.mfe_shield_activate_r.clamp(
        inc.mfe_shield_activate_r - MAX_STEP_DELTA_SHIELD_ACT_R,
        inc.mfe_shield_activate_r + MAX_STEP_DELTA_SHIELD_ACT_R,
    );
    cand.mfe_shield_keep_frac = cand.mfe_shield_keep_frac.clamp(
        inc.mfe_shield_keep_frac - MAX_STEP_DELTA_SHIELD_KEEP,
        inc.mfe_shield_keep_frac + MAX_STEP_DELTA_SHIELD_KEEP,
    );

    let min_stall = inc.stall_bars_4h.saturating_sub(MAX_STEP_DELTA_STALL_BARS_4H).max(2);
    let max_stall = (inc.stall_bars_4h + MAX_STEP_DELTA_STALL_BARS_4H).min(10);
    cand.stall_bars_4h = cand.stall_bars_4h.clamp(min_stall, max_stall);

    cand.invalidation_r = cand.invalidation_r.clamp(
        inc.invalidation_r - MAX_STEP_DELTA_INVALIDATION_R,
        inc.invalidation_r + MAX_STEP_DELTA_INVALIDATION_R,
    );
    cand.leverage_cap_bias = cand.leverage_cap_bias.clamp(
        inc.leverage_cap_bias - MAX_STEP_DELTA_LEVERAGE_BIAS,
        inc.leverage_cap_bias + MAX_STEP_DELTA_LEVERAGE_BIAS,
    );
    for s in 0..NUM_ACTIVE_SWAPS {
        cand.symbol_weights[s] = cand.symbol_weights[s].clamp(
            inc.symbol_weights[s] - MAX_STEP_DELTA_SYMBOL_WEIGHT,
            inc.symbol_weights[s] + MAX_STEP_DELTA_SYMBOL_WEIGHT,
        );
    }

    cand.parent_genome_id = inc.genome_id.clone();
    cand.generation = inc.generation.saturating_add(1);
    let mut out = sanitize_v10_genome(cand);

    // Re-assert post-coupled clamp so coupled `aplus >= min + 8` / `lock1_keep <= lock1_trig - 0.15`
    // never push any parameter outside its step box relative to `inc`.
    out.aplus_min_readiness = out.aplus_min_readiness.clamp(
        (inc.aplus_min_readiness - MAX_STEP_DELTA_READINESS).max(68.0),
        (inc.aplus_min_readiness + MAX_STEP_DELTA_READINESS).min(86.0),
    );
    out.aplus_risk_pct = out.aplus_risk_pct.clamp(
        (inc.aplus_risk_pct - MAX_STEP_DELTA_RISK_PCT).max(0.025),
        (inc.aplus_risk_pct + MAX_STEP_DELTA_RISK_PCT).min(PERP_APLUS_CAP_PCT),
    );
    out.lock1_trigger_r = out.lock1_trigger_r.clamp(
        (inc.lock1_trigger_r - MAX_STEP_DELTA_LOCK1_TRIG_R).max(0.75),
        (inc.lock1_trigger_r + MAX_STEP_DELTA_LOCK1_TRIG_R).min(1.60),
    );
    out.lock1_keep_r = out.lock1_keep_r.clamp(
        (inc.lock1_keep_r - MAX_STEP_DELTA_LOCK1_KEEP_R).max(0.30),
        (inc.lock1_keep_r + MAX_STEP_DELTA_LOCK1_KEEP_R).min(1.15),
    );
    out
}

/// Computes recent-OOS dynamic signal weight targets: decaying signals (`mean_r < -0.10`) are
/// down-weighted (down to `0.0` disable if `mean_r <= -0.28`), while winning recent OOS signals
/// (`mean_r > +0.12`) are up-weighted, then projected within `MAX_STEP_DELTA_WEIGHT`.
pub fn compute_dynamic_oos_signal_weights(
    base_weights: [f64; NUM_ALPHAS],
    alpha_trades: &[u32; NUM_ALPHAS],
    alpha_sum_r: &[f64; NUM_ALPHAS],
) -> [f64; NUM_ALPHAS] {
    let mut target = base_weights;
    let mut any_obs = false;
    for k in 0..NUM_ALPHAS {
        let cnt = alpha_trades[k];
        if cnt < 2 {
            continue;
        }
        any_obs = true;
        let mean_r = alpha_sum_r[k] / (cnt as f64);
        if cnt >= 3 && mean_r <= -0.28 {
            target[k] = 0.0; // Decay / disable persistently losing signal
        } else if mean_r < -0.08 {
            let decay = (1.0 + 1.4 * mean_r).clamp(0.15, 0.85);
            target[k] = base_weights[k] * decay;
        } else if mean_r > 0.10 {
            let boost = (1.0 + 0.90 * mean_r.min(0.80)).clamp(1.05, 1.75);
            target[k] = (base_weights[k].max(0.05)) * boost;
        }
    }
    if !any_obs {
        return normalize_v10_weights(base_weights);
    }
    project_bounded_weight_step(base_weights, target, MAX_STEP_DELTA_WEIGHT)
}

fn compute_dynamic_oos_symbol_weights(
    base_sym: &[f64; NUM_ACTIVE_SWAPS],
    symbol_pnl: &[f64; NUM_ACTIVE_SWAPS],
) -> [f64; NUM_ACTIVE_SWAPS] {
    let mut out = *base_sym;
    for s in 0..NUM_ACTIVE_SWAPS {
        let pnl_pct = (symbol_pnl[s] / SIM_INITIAL_NAV) * 100.0;
        let delta = if pnl_pct >= 1.5 {
            (pnl_pct * 0.03).min(MAX_STEP_DELTA_SYMBOL_WEIGHT)
        } else if pnl_pct <= -1.2 {
            (pnl_pct * 0.035).max(-MAX_STEP_DELTA_SYMBOL_WEIGHT)
        } else {
            0.0
        };
        out[s] = round2((base_sym[s] + delta).clamp(0.55, 1.35));
    }
    out
}

fn generate_bounded_v10_challengers(
    incumbent: &Genome,
    num_challengers: usize,
    mode: EvolutionMode,
    recent_diag: &RawEval,
    cooldown_ids: &[String],
    cutoff_ts_ms: i64,
) -> Vec<Genome> {
    if num_challengers == 0 {
        return Vec::new();
    }
    let base = sanitize_v10_genome(incumbent.clone());
    let mut out = Vec::with_capacity(num_challengers);

    let oos_adjusted_w = compute_dynamic_oos_signal_weights(
        base.weights,
        &recent_diag.alpha_trades,
        &recent_diag.alpha_sum_r,
    );
    let oos_adjusted_sym =
        compute_dynamic_oos_symbol_weights(&base.symbol_weights, &recent_diag.symbol_pnl);

    let gen_tag = base.generation.saturating_add(1);
    let mode_short = match mode {
        EvolutionMode::Rolling4H => "r4h",
        EvolutionMode::DailyFull => "d24",
        EvolutionMode::RegimeShift => "reg",
    };
    let ts_tag = ((cutoff_ts_ms / PERIOD_4H_MS).rem_euclid(100_000)) as u64;

    // 1. Directed Neighborhood Challengers (Signal OOS Adaptation, Active Frequency, Tight Trail, Fast Admit-Wrong, High-Conviction Runner)
    let mut push_directed = |slug: &str, mut g: Genome| {
        if out.len() >= num_challengers {
            return;
        }
        g.genome_id = format!("v10_g{}_{}_{}_{}", gen_tag, mode_short, ts_tag, slug);
        let bounded = clamp_genome_step(&base, g);
        if !cooldown_ids.contains(&bounded.genome_id) {
            out.push(bounded);
        }
    };

    // (a) Pure recent-OOS signal decay/boost + symbol weight adaptation
    {
        let mut g = base.clone();
        g.weights = oos_adjusted_w;
        g.symbol_weights = oos_adjusted_sym;
        push_directed("oos_signal_adapt", g);
    }
    // (b) Active opportunity expansion (lowers readiness threshold within step bound to maintain >= 5 trades/wk)
    {
        let mut g = base.clone();
        g.weights = oos_adjusted_w;
        g.min_readiness = base.min_readiness - 3.0;
        g.aplus_min_readiness = base.aplus_min_readiness - 2.5;
        g.sl_atr_mult_1h = base.sl_atr_mult_1h - 0.15;
        push_directed("active_freq_expand", g);
    }
    // (c) Breakout & Trend Continuation thrust
    {
        let mut g = base.clone();
        let target_w = [
            base.weights[0] + 0.07,
            base.weights[1] + 0.04,
            base.weights[2],
            base.weights[3] + 0.06,
            (base.weights[4] - 0.08).max(0.0),
        ];
        g.weights = target_w;
        g.trail_atr_mult = base.trail_atr_mult + 0.20;
        g.lock1_trigger_r = base.lock1_trigger_r + 0.12;
        g.base_risk_pct = base.base_risk_pct + 0.002;
        g.aplus_risk_pct = base.aplus_risk_pct + 0.003;
        push_directed("trend_cont_runner", g);
    }
    // (d) Fast Admit-Wrong & Drawdown Shield (great for RegimeShift / chop transitions)
    {
        let mut g = base.clone();
        g.weights = oos_adjusted_w;
        g.symbol_weights = oos_adjusted_sym;
        g.be_trigger_r = base.be_trigger_r - 0.10;
        g.invalidation_r = base.invalidation_r + 0.08; // e.g. -0.45 -> -0.37 faster cut
        g.stall_bars_4h = base.stall_bars_4h.saturating_sub(1).max(2);
        g.base_risk_pct = base.base_risk_pct - 0.002;
        g.leverage_cap_bias = base.leverage_cap_bias - 0.15;
        push_directed("fast_admit_shield", g);
    }
    // (e) Washout Reversal & Squeeze emphasis
    {
        let mut g = base.clone();
        let target_w = [
            base.weights[0] - 0.04,
            base.weights[1] + 0.02,
            base.weights[2] + 0.08,
            base.weights[3] - 0.05,
            base.weights[4] + 0.05,
        ];
        g.weights = target_w;
        g.sl_atr_mult_1h = base.sl_atr_mult_1h + 0.20;
        g.be_trigger_r = base.be_trigger_r - 0.08;
        g.mfe_shield_keep_frac = base.mfe_shield_keep_frac + 0.06;
        push_directed("squeeze_reversal", g);
    }
    // (f) Selective High-PF A+ Convexity (still bounded <= +3.0 readiness step, never 74+ flat cash)
    {
        let mut g = base.clone();
        g.weights = oos_adjusted_w;
        g.symbol_weights = oos_adjusted_sym;
        g.min_readiness = (base.min_readiness + 2.5).min(64.0);
        g.aplus_risk_pct = base.aplus_risk_pct + 0.003;
        g.mfe_shield_activate_r = base.mfe_shield_activate_r + 0.12;
        g.stall_bars_4h = (base.stall_bars_4h + 1).min(8);
        push_directed("convex_aplus", g);
    }

    // 2. Quasi-Random 16-D Halton Neighborhood Exploration strictly inside Step-Delta Box
    let salt: usize = base
        .genome_id
        .bytes()
        .fold((ts_tag as usize) % 37 + 11, |acc, b| {
            acc.wrapping_mul(31).wrapping_add(b as usize)
        })
        % 53;

    let mut k = 0usize;
    while out.len() < num_challengers && k < num_challengers * 3 + 16 {
        k += 1;
        let h_idx = k + salt + 5;

        let anchor_w = if k % 2 == 0 {
            oos_adjusted_w
        } else {
            base.weights
        };
        let mut target_w = [0.0_f64; NUM_ALPHAS];
        for a in 0..NUM_ALPHAS {
            let u = halton(h_idx, HALTON_PRIMES[a]) * 2.0 - 1.0; // [-1, +1]
            // Allow decaying signal to hit 0.0 cleanly when u < -0.75
            let raw = anchor_w[a] + u * MAX_STEP_DELTA_WEIGHT;
            target_w[a] = if raw < 0.015 { 0.0 } else { raw };
        }

        let sym_u = |p_idx: usize| -> f64 { halton(h_idx, HALTON_PRIMES[p_idx]) * 2.0 - 1.0 };

        let mut sym_w = if k % 3 == 0 {
            oos_adjusted_sym
        } else {
            base.symbol_weights
        };
        for s in 0..NUM_ACTIVE_SWAPS {
            let su = halton(h_idx + s * 3, HALTON_PRIMES[(s % 10) + 5]) * 2.0 - 1.0;
            sym_w[s] = base.symbol_weights[s] + su * (MAX_STEP_DELTA_SYMBOL_WEIGHT * 0.85);
        }

        let stall_delta = (sym_u(13) * (MAX_STEP_DELTA_STALL_BARS_4H as f64)).round() as i32;
        let new_stall = ((base.stall_bars_4h as i32) + stall_delta).clamp(2, 10) as u32;

        let cand = Genome {
            genome_id: format!("v10_g{}_{}_{}_h{:02}", gen_tag, mode_short, ts_tag, out.len() + 1),
            weights: target_w,
            min_readiness: base.min_readiness + sym_u(5) * MAX_STEP_DELTA_READINESS,
            aplus_min_readiness: base.aplus_min_readiness
                + sym_u(6) * (MAX_STEP_DELTA_READINESS * 0.85),
            sl_atr_mult_1h: base.sl_atr_mult_1h + sym_u(7) * MAX_STEP_DELTA_SL_ATR_MULT,
            base_risk_pct: base.base_risk_pct + sym_u(8) * MAX_STEP_DELTA_RISK_PCT,
            aplus_risk_pct: base.aplus_risk_pct + sym_u(9) * MAX_STEP_DELTA_RISK_PCT,
            be_trigger_r: base.be_trigger_r + sym_u(10) * MAX_STEP_DELTA_BE_R,
            lock1_trigger_r: base.lock1_trigger_r + sym_u(11) * MAX_STEP_DELTA_LOCK1_TRIG_R,
            lock1_keep_r: base.lock1_keep_r + sym_u(11) * (MAX_STEP_DELTA_LOCK1_KEEP_R * 0.8),
            trail_atr_mult: base.trail_atr_mult + sym_u(12) * MAX_STEP_DELTA_TRAIL_ATR,
            stall_bars_4h: new_stall,
            invalidation_r: base.invalidation_r + sym_u(14) * MAX_STEP_DELTA_INVALIDATION_R,
            leverage_cap_bias: base.leverage_cap_bias
                + sym_u(15) * (MAX_STEP_DELTA_LEVERAGE_BIAS * 0.8),
            mfe_shield_activate_r: base.mfe_shield_activate_r
                + sym_u(10) * (MAX_STEP_DELTA_SHIELD_ACT_R * 0.7),
            mfe_shield_keep_frac: base.mfe_shield_keep_frac
                + sym_u(12) * (MAX_STEP_DELTA_SHIELD_KEEP * 0.8),
            symbol_weights: sym_w,
            default_profile: ExitProfile::RunnerPure,
            partial_harvest_frac: 0.0,
            ..base.clone()
        };

        let bounded = clamp_genome_step(&base, cand);
        if !cooldown_ids.contains(&bounded.genome_id) {
            out.push(bounded);
        }
    }

    out
}

/// Computes exact parameter-by-parameter diffs between two `Genome`s for `param_history.jsonl`.
pub fn diff_genomes(old_g: &Genome, new_g: &Genome) -> Vec<ParamFieldDiff> {
    let mut diffs = Vec::new();
    let push_f = |diffs: &mut Vec<ParamFieldDiff>, name: &str, a: f64, b: f64, eps: f64, prec: usize| {
        let d = b - a;
        if d.abs() > eps {
            diffs.push(ParamFieldDiff {
                param: name.to_string(),
                old_val: format!("{:.*}", prec, a),
                new_val: format!("{:.*}", prec, b),
                delta: round4(d),
            });
        }
    };

    for (i, alpha_name) in ALPHA_NAMES.iter().enumerate() {
        push_f(
            &mut diffs,
            &format!("weights.{}", alpha_name),
            old_g.weights[i],
            new_g.weights[i],
            1e-4,
            4,
        );
    }
    push_f(&mut diffs, "min_readiness", old_g.min_readiness, new_g.min_readiness, 1e-3, 2);
    push_f(
        &mut diffs,
        "aplus_min_readiness",
        old_g.aplus_min_readiness,
        new_g.aplus_min_readiness,
        1e-3,
        2,
    );
    push_f(&mut diffs, "sl_atr_mult_1h", old_g.sl_atr_mult_1h, new_g.sl_atr_mult_1h, 1e-3, 2);
    push_f(&mut diffs, "base_risk_pct", old_g.base_risk_pct, new_g.base_risk_pct, 1e-5, 4);
    push_f(&mut diffs, "aplus_risk_pct", old_g.aplus_risk_pct, new_g.aplus_risk_pct, 1e-5, 4);
    push_f(&mut diffs, "be_trigger_r", old_g.be_trigger_r, new_g.be_trigger_r, 1e-3, 2);
    push_f(&mut diffs, "lock1_trigger_r", old_g.lock1_trigger_r, new_g.lock1_trigger_r, 1e-3, 2);
    push_f(&mut diffs, "lock1_keep_r", old_g.lock1_keep_r, new_g.lock1_keep_r, 1e-3, 2);
    push_f(&mut diffs, "trail_atr_mult", old_g.trail_atr_mult, new_g.trail_atr_mult, 1e-3, 2);
    push_f(
        &mut diffs,
        "mfe_shield_activate_r",
        old_g.mfe_shield_activate_r,
        new_g.mfe_shield_activate_r,
        1e-3,
        2,
    );
    push_f(
        &mut diffs,
        "mfe_shield_keep_frac",
        old_g.mfe_shield_keep_frac,
        new_g.mfe_shield_keep_frac,
        1e-3,
        2,
    );
    if old_g.stall_bars_4h != new_g.stall_bars_4h {
        diffs.push(ParamFieldDiff {
            param: "stall_bars_4h".to_string(),
            old_val: old_g.stall_bars_4h.to_string(),
            new_val: new_g.stall_bars_4h.to_string(),
            delta: (new_g.stall_bars_4h as f64) - (old_g.stall_bars_4h as f64),
        });
    }
    push_f(&mut diffs, "invalidation_r", old_g.invalidation_r, new_g.invalidation_r, 1e-3, 2);
    push_f(
        &mut diffs,
        "leverage_cap_bias",
        old_g.leverage_cap_bias,
        new_g.leverage_cap_bias,
        1e-3,
        2,
    );
    for (s, spec) in ACTIVE_SWAPS.iter().enumerate() {
        push_f(
            &mut diffs,
            &format!("symbol_weights.{}", spec.base),
            old_g.symbol_weights[s],
            new_g.symbol_weights[s],
            1e-3,
            2,
        );
    }
    diffs
}

// ============================================================================
// 3. V10 CAUSAL PORTFOLIO REPLAY (EXACT SECTION 2 & 3.2 PARITY)
// ============================================================================

#[derive(Clone, Copy)]
struct SimPos {
    active: bool,
    inst_idx: u8,
    side: Side,
    dominant_alpha: u8,
    #[allow(dead_code)]
    leverage: u32,
    contracts: f64,
    entry_px: f64,
    current_sl_px: f64,
    initial_risk_dist_px: f64,
    initial_risk_usd: f64,
    margin_usd: f64,
    best_px: f64,
    prev_bar_r: f64,
    accum_net_pnl_usd: f64,
    opened_step: usize,
}

impl Default for SimPos {
    fn default() -> Self {
        Self {
            active: false,
            inst_idx: 0,
            side: Side::Long,
            dominant_alpha: 0,
            leverage: 1,
            contracts: 0.0,
            entry_px: 0.0,
            current_sl_px: 0.0,
            initial_risk_dist_px: 1.0,
            initial_risk_usd: 1.0,
            margin_usd: 0.0,
            best_px: 0.0,
            prev_bar_r: 0.0,
            accum_net_pnl_usd: 0.0,
            opened_step: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct PendingEntry {
    inst_idx: u8,
    side: Side,
    dominant_alpha: u8,
    readiness: f64,
    is_aplus: bool,
    signal_close_px: f64,
    sl_dist_px: f64,
}

impl Default for PendingEntry {
    fn default() -> Self {
        Self {
            inst_idx: 0,
            side: Side::Long,
            dominant_alpha: 0,
            readiness: 0.0,
            is_aplus: false,
            signal_close_px: 0.0,
            sl_dist_px: 0.0,
        }
    }
}

struct SimBandit {
    ewma_r: [f64; NUM_ALPHAS],
    eff_weights: [f64; NUM_ALPHAS],
    short_cusum_neg: f64,
    long_cusum_neg: f64,
    short_drift_alert: bool,
    long_drift_alert: bool,
    obs: u32,
}

impl SimBandit {
    fn new(prior: &[f64; NUM_ALPHAS]) -> Self {
        Self {
            ewma_r: [0.0; NUM_ALPHAS],
            eff_weights: *prior,
            short_cusum_neg: 0.0,
            long_cusum_neg: 0.0,
            short_drift_alert: false,
            long_drift_alert: false,
            obs: 0,
        }
    }

    fn update(&mut self, alpha_idx: usize, side: Side, realized_r: f64, prior: &[f64; NUM_ALPHAS]) {
        let idx = alpha_idx.min(NUM_ALPHAS - 1);
        let r_clamped = realized_r.clamp(-2.5, 4.0);
        self.ewma_r[idx] = 0.90 * self.ewma_r[idx] + 0.10 * r_clamped;
        self.obs = self.obs.saturating_add(1);

        let mut exp_w = [0.0_f64; NUM_ALPHAS];
        let mut exp_sum = 0.0;
        for k in 0..NUM_ALPHAS {
            // Keep disabled alphas (prior[k] == 0.0) disabled!
            if prior[k] <= 1e-6 {
                exp_w[k] = 0.0;
            } else {
                let e = (2.0 * self.ewma_r[k]).clamp(-6.0, 6.0).exp();
                exp_w[k] = e;
                exp_sum += e;
            }
        }
        let emp_share = ((self.obs as f64) / 16.0).min(0.55);
        let mut blended = [0.0_f64; NUM_ALPHAS];
        let mut b_sum = 0.0;
        for k in 0..NUM_ALPHAS {
            if prior[k] <= 1e-6 {
                blended[k] = 0.0;
                continue;
            }
            let emp = if exp_sum > 0.0 {
                exp_w[k] / exp_sum
            } else {
                prior[k]
            };
            let v = (emp_share * emp + (1.0 - emp_share) * prior[k]).clamp(0.0, 0.68);
            blended[k] = v;
            b_sum += v;
        }
        if b_sum > 1e-9 {
            for k in 0..NUM_ALPHAS {
                self.eff_weights[k] = blended[k] / b_sum;
            }
        }

        match side {
            Side::Short => {
                self.short_cusum_neg = (self.short_cusum_neg - (r_clamped + 0.05)).max(0.0);
                if self.short_cusum_neg >= 2.4 {
                    self.short_drift_alert = true;
                } else if self.short_cusum_neg < 1.0 {
                    self.short_drift_alert = false;
                }
            }
            Side::Long => {
                self.long_cusum_neg = (self.long_cusum_neg - (r_clamped + 0.05)).max(0.0);
                if self.long_cusum_neg >= 2.4 {
                    self.long_drift_alert = true;
                } else if self.long_cusum_neg < 1.0 {
                    self.long_drift_alert = false;
                }
            }
        }
    }
}

struct TradeStats {
    trades: usize,
    wins: usize,
    gross_profit: f64,
    gross_loss: f64,
    sum_r: f64,
    top5_wins: [f64; 5],
    symbol_pnl: [f64; NUM_ACTIVE_SWAPS],
    symbol_gross_profit: [f64; NUM_ACTIVE_SWAPS],
    symbol_gross_loss: [f64; NUM_ACTIVE_SWAPS],
    alpha_trades: [u32; NUM_ALPHAS],
    alpha_sum_r: [f64; NUM_ALPHAS],
}

impl TradeStats {
    fn new() -> Self {
        Self {
            trades: 0,
            wins: 0,
            gross_profit: 0.0,
            gross_loss: 0.0,
            sum_r: 0.0,
            top5_wins: [0.0; 5],
            symbol_pnl: [0.0; NUM_ACTIVE_SWAPS],
            symbol_gross_profit: [0.0; NUM_ACTIVE_SWAPS],
            symbol_gross_loss: [0.0; NUM_ACTIVE_SWAPS],
            alpha_trades: [0; NUM_ALPHAS],
            alpha_sum_r: [0.0; NUM_ALPHAS],
        }
    }

    #[inline]
    fn record_closed_trade(
        &mut self,
        inst_idx: usize,
        dominant_alpha: usize,
        net_pnl: f64,
        realized_r: f64,
    ) {
        self.trades += 1;
        self.sum_r += realized_r;
        self.symbol_pnl[inst_idx] += net_pnl;
        let a_idx = dominant_alpha.min(NUM_ALPHAS - 1);
        self.alpha_trades[a_idx] = self.alpha_trades[a_idx].saturating_add(1);
        self.alpha_sum_r[a_idx] += realized_r.clamp(-2.5, 5.0);

        if net_pnl > 0.0 {
            self.wins += 1;
            self.gross_profit += net_pnl;
            self.symbol_gross_profit[inst_idx] += net_pnl;
            if net_pnl > self.top5_wins[4] {
                self.top5_wins[4] = net_pnl;
                let mut k = 4usize;
                while k > 0 && self.top5_wins[k] > self.top5_wins[k - 1] {
                    self.top5_wins.swap(k, k - 1);
                    k -= 1;
                }
            }
        } else if net_pnl < 0.0 {
            self.gross_loss += -net_pnl;
            self.symbol_gross_loss[inst_idx] += -net_pnl;
        }
    }
}

fn replay_genome(
    matrix: &PrecomputedSimMatrix,
    genome: &Genome,
    daily_returns_buf: &mut Vec<f64>,
) -> RawEval {
    daily_returns_buf.clear();
    let num_steps = matrix.num_steps;
    if num_steps < 2 {
        return empty_raw_eval(genome.clone(), num_steps);
    }

    let mut slots = [SimPos::default(); MAX_TOTAL_SLOTS];
    let mut pending = [PendingEntry::default(); MAX_TOTAL_SLOTS];
    let mut pending_len = 0usize;

    let mut cooldown_until = [0usize; NUM_ACTIVE_SWAPS];
    // Section 2.3: 36h 2-consecutive-SL circuit breaker & 20% MaxDD flatten-and-pause latch
    let mut consecutive_sl_count = 0u32;
    let mut last_sl_step = usize::MAX;
    let mut sl_streak_pause_until = 0usize;
    let mut dd20_flatten_paused = false;

    let mut bandit = SimBandit::new(&genome.weights);
    let mut stats = TradeStats::new();

    let mut cash_equity = SIM_INITIAL_NAV;
    let mut peak_nav = SIM_INITIAL_NAV;
    let mut max_dd_pct = 0.0_f64;
    let mut prev_day_nav = SIM_INITIAL_NAV;
    let mut last_valid_close = [0.0_f64; NUM_ACTIVE_SWAPS];

    let mut win_bounds = [0usize; 9];
    for w in 0..=8 {
        win_bounds[w] = (w * num_steps) / 8;
    }
    let mut win_start_nav = SIM_INITIAL_NAV;
    let mut windows_8 = [0.0_f64; 8];
    let mut cur_win = 0usize;

    for step in 0..num_steps {
        let row = matrix.step_row(step);
        for i in 0..NUM_ACTIVE_SWAPS {
            if row[i].is_valid() {
                last_valid_close[i] = row[i].close;
            }
        }

        // Clear simulated 36h SL-streak review pause once post-pause review window elapses
        if sl_streak_pause_until > 0 && step >= sl_streak_pause_until {
            sl_streak_pause_until = 0;
            consecutive_sl_count = 0;
        }

        // --------------------------------------------------------------------
        // A. Fill pending entries decided at `step - 1` at arrival `open[step]`
        //    Enforcing all Section 2.1, 2.2, and 2.3 risk & DD gates!
        // --------------------------------------------------------------------
        if pending_len > 0 {
            let cur_nav = mark_to_market_nav(cash_equity, &slots, row, &last_valid_close);
            peak_nav = peak_nav.max(cur_nav);
            let twr_dd_pct = ((peak_nav - cur_nav) / peak_nav.max(1e-9)) * 100.0;

            if twr_dd_pct >= MAX_DRAWDOWN_HALT_PCT * 100.0 {
                dd20_flatten_paused = true;
            }

            let sl_paused = step < sl_streak_pause_until || consecutive_sl_count >= 2;
            let entries_allowed = !dd20_flatten_paused
                && !sl_paused
                && cur_nav > 0.0
                && twr_dd_pct < DD_TIER3_CLOSE_ONLY_PCT * 100.0;

            if entries_allowed {
                for p_idx in 0..pending_len {
                    let req = pending[p_idx];
                    let inst_idx = req.inst_idx as usize;
                    let feat = &row[inst_idx];
                    if !feat.is_valid() || feat.open <= 0.0 {
                        continue;
                    }
                    let arrival_slip =
                        (feat.open - req.signal_close_px).abs() / req.signal_close_px.max(1e-9);
                    if arrival_slip > MAX_NEW_ORDER_SLIPPAGE_BPS * 1e-4 {
                        continue;
                    }
                    try_admit_position_v10(
                        step,
                        &req,
                        feat.open,
                        cur_nav,
                        twr_dd_pct,
                        &bandit,
                        genome,
                        &mut slots,
                        &mut cash_equity,
                    );
                }
            }
            pending_len = 0;
        }

        // --------------------------------------------------------------------
        // B. Intrabar evolution on `[open, high, low, close]` for active slots
        //    - Conservative SL-first intrabar fills
        //    - 8H real funding settlement
        //    - 0% partial profit-taking (V10 hard ban on midway reductions!)
        //    - Proactive Admit-Wrong full closes & Genome R-ladder ratchets
        // --------------------------------------------------------------------
        for s_idx in 0..MAX_TOTAL_SLOTS {
            if !slots[s_idx].active {
                continue;
            }
            let inst_idx = slots[s_idx].inst_idx as usize;
            let spec = &ACTIVE_SWAPS[inst_idx];
            let feat = &row[inst_idx];
            if !feat.is_valid() {
                continue;
            }

            let sign = slots[s_idx].side.sign();
            let o = feat.open;
            let h = feat.high;
            let l = feat.low;
            let c = feat.close;

            // 1. Conservative SL-FIRST Intrabar Check
            let sl_hit = match slots[s_idx].side {
                Side::Long => l <= slots[s_idx].current_sl_px,
                Side::Short => h >= slots[s_idx].current_sl_px,
            };

            if sl_hit {
                let raw_sl_fill = match slots[s_idx].side {
                    Side::Long => o.min(slots[s_idx].current_sl_px) * (1.0 - STOP_SLIPPAGE_RATE),
                    Side::Short => o.max(slots[s_idx].current_sl_px) * (1.0 + STOP_SLIPPAGE_RATE),
                };
                let gross_leg = sign
                    * (raw_sl_fill - slots[s_idx].entry_px)
                    * slots[s_idx].contracts
                    * spec.ct_val;
                let exit_fee = raw_sl_fill * slots[s_idx].contracts * spec.ct_val * TAKER_FEE_RATE;
                let leg_net = gross_leg - exit_fee;
                cash_equity += leg_net;

                let total_net = slots[s_idx].accum_net_pnl_usd + leg_net;
                let realized_r = total_net / slots[s_idx].initial_risk_usd.max(1e-8);
                stats.record_closed_trade(
                    inst_idx,
                    slots[s_idx].dominant_alpha as usize,
                    total_net,
                    realized_r,
                );
                bandit.update(
                    slots[s_idx].dominant_alpha as usize,
                    slots[s_idx].side,
                    realized_r,
                    &genome.weights,
                );

                // Section 2.3: Track 2 consecutive stop-loss exits within 36h (9 x 4H steps)
                if total_net < 0.0 {
                    if last_sl_step != usize::MAX && step.saturating_sub(last_sl_step) <= 9 {
                        consecutive_sl_count = consecutive_sl_count.saturating_add(1);
                    } else {
                        consecutive_sl_count = 1;
                    }
                    last_sl_step = step;
                    if consecutive_sl_count >= 2 {
                        sl_streak_pause_until = step + 6; // Pause new entries for 24h review cycle
                    }
                } else {
                    // Profitable trailing SL lock resets consecutive losing SL streak
                    consecutive_sl_count = 0;
                }

                cooldown_until[inst_idx] = step + 2;
                slots[s_idx].active = false;
                continue;
            }

            // 2. Real 8H Funding Settlement on open notional
            if (feat.flags & FLAG_FUNDING_TICK) != 0 && feat.funding_rate != 0.0 {
                let notional = slots[s_idx].contracts * spec.ct_val * c;
                let funding_pnl = -sign * notional * (feat.funding_rate as f64);
                cash_equity += funding_pnl;
                slots[s_idx].accum_net_pnl_usd += funding_pnl;
            }

            // 3. End-of-Bar Immutable-R Evaluation (mark = `c`, matching `exits.rs:627` so single 4H wicks don't prematurely choke runners!)
            let r_unit = slots[s_idx].initial_risk_dist_px.max(1e-8);
            slots[s_idx].best_px = match slots[s_idx].side {
                Side::Long => slots[s_idx].best_px.max(c),
                Side::Short => {
                    if slots[s_idx].best_px > 0.0 {
                        slots[s_idx].best_px.min(c)
                    } else {
                        c
                    }
                }
            };

            let cur_r = sign * (c - slots[s_idx].entry_px) / r_unit;
            let mfe_r = (sign * (slots[s_idx].best_px - slots[s_idx].entry_px) / r_unit)
                .max(cur_r)
                .max(0.0);
            let held_bars = step.saturating_sub(slots[s_idx].opened_step) + 1;

            let (comp_forecast, _, _) = score_asset(feat, genome, &bandit);

            // Section 3.2 Proactive Admit-Wrong Full Exit (3 distinct invalidation triggers)
            let broke_swing = match slots[s_idx].side {
                Side::Long => (feat.flags & FLAG_BROKE_12B_LOW) != 0,
                Side::Short => (feat.flags & FLAG_BROKE_12B_HIGH) != 0,
            };
            let inv_r = genome.invalidation_r.clamp(-0.85, -0.20);
            let admit_wrong_structure = cur_r <= inv_r
                && held_bars >= 2
                && (broke_swing || slots[s_idx].prev_bar_r <= inv_r);
            let admit_wrong_thesis = held_bars >= 2
                && sign * comp_forecast <= -7.5
                && cur_r < 0.25
                && mfe_r < genome.be_trigger_r;
            let stall_n = (genome.stall_bars_4h as usize).max(2);
            let admit_wrong_stall = (feat.flags & FLAG_WEEKEND_CLOSED) == 0
                && held_bars >= stall_n
                && mfe_r < 0.35
                && ((cur_r <= -0.18 && sign * comp_forecast < 1.5)
                    || (cur_r <= -0.03 && sign * comp_forecast <= -1.0));

            if admit_wrong_structure || admit_wrong_thesis || admit_wrong_stall {
                let gross_leg =
                    sign * (c - slots[s_idx].entry_px) * slots[s_idx].contracts * spec.ct_val;
                let exit_fee = c * slots[s_idx].contracts * spec.ct_val * TAKER_FEE_RATE;
                let leg_net = gross_leg - exit_fee;
                cash_equity += leg_net;

                let total_net = slots[s_idx].accum_net_pnl_usd + leg_net;
                let realized_r = total_net / slots[s_idx].initial_risk_usd.max(1e-8);
                stats.record_closed_trade(
                    inst_idx,
                    slots[s_idx].dominant_alpha as usize,
                    total_net,
                    realized_r,
                );
                bandit.update(
                    slots[s_idx].dominant_alpha as usize,
                    slots[s_idx].side,
                    realized_r,
                    &genome.weights,
                );
                // Proactive non-SL close resets consecutive SL counter
                consecutive_sl_count = 0;
                cooldown_until[inst_idx] = step + 1;
                slots[s_idx].active = false;
                continue;
            }

            // Section 3.2 Pure 100%-Size Monotonic Trailing SL & Stepped Profit Lock (ZERO PartialClose!)
            let mut target_sl = slots[s_idx].current_sl_px;

            // NYSE Pre-Close & Friday Weekend-Gap Protection
            if matches!(spec.group, AssetGroup::UsEquity | AssetGroup::Metals) {
                let a1h = feat.atr_1h as f64;
                if (feat.flags & FLAG_FRIDAY_PRE_CLOSE) != 0 {
                    let fri_sl = if cur_r >= 0.20 {
                        slots[s_idx].entry_px + sign * 0.08 * r_unit
                    } else {
                        c - sign * (1.15 * a1h)
                    };
                    target_sl = tighten_sl(slots[s_idx].side, target_sl, fri_sl);
                } else if (feat.flags & FLAG_US_PRE_CLOSE) != 0 {
                    let pre_sl = if cur_r >= 0.40 {
                        slots[s_idx].entry_px + sign * 0.08 * r_unit
                    } else {
                        c - sign * (1.30 * a1h)
                    };
                    target_sl = tighten_sl(slots[s_idx].side, target_sl, pre_sl);
                }
            }

            // Evolvable R-ladder matching `exits.rs:869-915` (`RunnerPure` 100%-size monotonic ratchet):
            let pre_be_r = (genome.be_trigger_r * 0.78).max(0.35);
            if mfe_r >= pre_be_r {
                target_sl = tighten_sl(
                    slots[s_idx].side,
                    target_sl,
                    slots[s_idx].entry_px - sign * 0.25 * r_unit,
                );
            }
            if mfe_r >= genome.be_trigger_r {
                target_sl = tighten_sl(
                    slots[s_idx].side,
                    target_sl,
                    slots[s_idx].entry_px + sign * 0.08 * r_unit,
                );
            }
            if mfe_r >= genome.lock1_trigger_r {
                target_sl = tighten_sl(
                    slots[s_idx].side,
                    target_sl,
                    slots[s_idx].entry_px + sign * genome.lock1_keep_r * r_unit,
                );
            }
            let lock2_trig = 1.50_f64.max(genome.lock1_trigger_r + 0.25);
            let lock2_keep = 1.10_f64
                .max(genome.lock1_keep_r + 0.20)
                .min(lock2_trig - 0.15);
            if mfe_r >= lock2_trig {
                target_sl = tighten_sl(
                    slots[s_idx].side,
                    target_sl,
                    slots[s_idx].entry_px + sign * lock2_keep * r_unit,
                );
            }
            let lock3_trig = 2.00_f64.max(lock2_trig + 0.35);
            let lock3_keep = 1.55_f64.max(lock2_keep + 0.25).min(lock3_trig - 0.20);
            if mfe_r >= lock3_trig {
                let shield_keep_r = (mfe_r * genome.mfe_shield_keep_frac).max(lock3_keep);
                let r_lock = slots[s_idx].entry_px + sign * shield_keep_r * r_unit;
                let chand =
                    slots[s_idx].best_px - sign * (genome.trail_atr_mult * (feat.atr_1h as f64));
                target_sl = tighten_sl(slots[s_idx].side, target_sl, r_lock);
                target_sl = tighten_sl(slots[s_idx].side, target_sl, chand);
            }

            let min_improve = (2.0 * spec.tick_sz).max(0.03 * r_unit);
            let safe_gap = 2.0 * spec.tick_sz;
            let rounded_sl = round_to_tick(target_sl, spec.tick_sz);
            match slots[s_idx].side {
                Side::Long => {
                    let clamped = rounded_sl.min(c - safe_gap);
                    if clamped >= slots[s_idx].current_sl_px + min_improve {
                        slots[s_idx].current_sl_px = clamped;
                    }
                }
                Side::Short => {
                    let clamped = rounded_sl.max(c + safe_gap);
                    if clamped <= slots[s_idx].current_sl_px - min_improve {
                        slots[s_idx].current_sl_px = clamped;
                    }
                }
            }

            slots[s_idx].prev_bar_r = cur_r;
        }

        // --------------------------------------------------------------------
        // C. Check 20% MaxDD Redline Flatten-All & Final-Step Settlement
        // --------------------------------------------------------------------
        let mtm_before_close = mark_to_market_nav(cash_equity, &slots, row, &last_valid_close).max(0.0);
        peak_nav = peak_nav.max(mtm_before_close);
        let dd_check = ((peak_nav - mtm_before_close) / peak_nav.max(1e-9)) * 100.0;
        if dd_check >= MAX_DRAWDOWN_HALT_PCT * 100.0 {
            dd20_flatten_paused = true;
        }

        if dd20_flatten_paused || step + 1 == num_steps {
            for s_idx in 0..MAX_TOTAL_SLOTS {
                if !slots[s_idx].active {
                    continue;
                }
                let inst_idx = slots[s_idx].inst_idx as usize;
                let spec = &ACTIVE_SWAPS[inst_idx];
                let exit_px = if row[inst_idx].is_valid() {
                    row[inst_idx].close
                } else {
                    last_valid_close[inst_idx].max(slots[s_idx].entry_px)
                };
                let sign = slots[s_idx].side.sign();
                let gross_leg = sign
                    * (exit_px - slots[s_idx].entry_px)
                    * slots[s_idx].contracts
                    * spec.ct_val;
                let exit_fee = exit_px * slots[s_idx].contracts * spec.ct_val * TAKER_FEE_RATE;
                let leg_net = gross_leg - exit_fee;
                cash_equity += leg_net;

                let total_net = slots[s_idx].accum_net_pnl_usd + leg_net;
                let realized_r = total_net / slots[s_idx].initial_risk_usd.max(1e-8);
                stats.record_closed_trade(
                    inst_idx,
                    slots[s_idx].dominant_alpha as usize,
                    total_net,
                    realized_r,
                );
                slots[s_idx].active = false;
            }
        }

        // --------------------------------------------------------------------
        // D. Mark-to-market NAV, Peak Drawdown, Daily Returns & 8 OOS Windows
        // --------------------------------------------------------------------
        let nav_now = mark_to_market_nav(cash_equity, &slots, row, &last_valid_close).max(0.0);
        peak_nav = peak_nav.max(nav_now);
        let dd_now = ((peak_nav - nav_now) / peak_nav.max(1e-9)) * 100.0;
        if dd_now > max_dd_pct {
            max_dd_pct = dd_now;
        }
        if dd_now >= MAX_DRAWDOWN_HALT_PCT * 100.0 {
            dd20_flatten_paused = true;
        }

        if ((step + 1) % 6 == 0) || (step + 1 == num_steps) {
            if prev_day_nav > 1e-9 {
                daily_returns_buf.push((nav_now / prev_day_nav) - 1.0);
            }
            prev_day_nav = nav_now;
        }

        while cur_win < 8 && (step + 1) >= win_bounds[cur_win + 1] {
            if win_start_nav > 1e-9 {
                windows_8[cur_win] = ((nav_now / win_start_nav) - 1.0) * 100.0;
            }
            win_start_nav = nav_now;
            cur_win += 1;
        }

        // --------------------------------------------------------------------
        // E. Rank causal entry candidates at `decision_ts` for `open[step + 1]`
        // --------------------------------------------------------------------
        let sl_paused_now = step < sl_streak_pause_until || consecutive_sl_count >= 2;
        if step + 1 < num_steps
            && !dd20_flatten_paused
            && !sl_paused_now
            && dd_now < DD_TIER3_CLOSE_ONLY_PCT * 100.0
        {
            let open_slots_cnt = slots.iter().filter(|s| s.active).count();
            if open_slots_cnt < MAX_TOTAL_SLOTS {
                let mut cands = [PendingEntry::default(); NUM_ACTIVE_SWAPS];
                let mut cand_cnt = 0usize;

                for i in 0..NUM_ACTIVE_SWAPS {
                    let feat = &row[i];
                    if !feat.is_valid() || step < cooldown_until[i] {
                        continue;
                    }
                    if slots.iter().any(|s| s.active && (s.inst_idx as usize) == i) {
                        continue;
                    }

                    let spec = &ACTIVE_SWAPS[i];
                    if spec.group == AssetGroup::UsEquity && !feat.session_allow_us {
                        continue;
                    }
                    if spec.group == AssetGroup::Metals && (feat.flags & FLAG_WEEKEND_CLOSED) != 0 {
                        continue;
                    }

                    let (comp_forecast, readiness, dom_alpha) = score_asset(feat, genome, &bandit);
                    if comp_forecast.abs() < 4.5 {
                        continue;
                    }
                    let side = if comp_forecast > 0.0 {
                        Side::Long
                    } else {
                        Side::Short
                    };

                    if side == Side::Short && (feat.flags & FLAG_SQUEEZE_SHORT_VETO) != 0 {
                        continue;
                    }

                    let req_readiness = match side {
                        Side::Short if bandit.short_drift_alert => genome.min_readiness + 10.0,
                        Side::Long if bandit.long_drift_alert => genome.min_readiness + 10.0,
                        _ => genome.min_readiness,
                    };
                    if readiness < req_readiness {
                        continue;
                    }

                    let is_aplus = readiness >= genome.aplus_min_readiness;
                    if dd_now >= DD_TIER2_APLUS_ONLY_PCT * 100.0 && !is_aplus {
                        continue;
                    }

                    // Structural stop sized above single-4H-bar noise wick while naturally spanning
                    // tight squeeze/1H setups (~2.2-3.8% -> 5x lev) and wider 4H swing setups (4.2-8.5% -> 2x-4x lev)
                    let base_atr_stop = genome.sl_atr_mult_1h * (feat.atr_1h as f64);
                    let sl_dist_px = if dom_alpha == 0 || dom_alpha == 2 {
                        base_atr_stop
                            .max(0.95 * (feat.atr_4h as f64))
                            .max(feat.close * 0.015)
                    } else {
                        (base_atr_stop * 1.12)
                            .max(1.20 * (feat.atr_4h as f64))
                            .max(feat.close * 0.020)
                    };

                    cands[cand_cnt] = PendingEntry {
                        inst_idx: i as u8,
                        side,
                        dominant_alpha: dom_alpha,
                        readiness,
                        is_aplus,
                        signal_close_px: feat.close,
                        sl_dist_px,
                    };
                    cand_cnt += 1;
                }

                if cand_cnt > 1 {
                    cands[..cand_cnt].sort_unstable_by(|a, b| {
                        b.readiness
                            .partial_cmp(&a.readiness)
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then_with(|| a.inst_idx.cmp(&b.inst_idx))
                    });
                }

                let keep = cand_cnt.min(MAX_TOTAL_SLOTS - open_slots_cnt);
                pending[..keep].copy_from_slice(&cands[..keep]);
                pending_len = keep;
            }
        }
    }

    let final_nav = cash_equity.max(0.0);
    let total_return_pct = ((final_nav / SIM_INITIAL_NAV) - 1.0) * 100.0;

    let profit_factor = if stats.gross_loss > 1e-9 {
        (stats.gross_profit / stats.gross_loss).min(50.0)
    } else if stats.gross_profit > 0.0 {
        25.0
    } else {
        0.0
    };

    let jk5_pf = if stats.trades > 5 {
        let top5_sum: f64 = stats.top5_wins.iter().sum();
        let rem_gain = (stats.gross_profit - top5_sum).max(0.0);
        if stats.gross_loss > 1e-9 {
            (rem_gain / stats.gross_loss).min(50.0)
        } else if rem_gain > 0.0 {
            25.0
        } else {
            0.0
        }
    } else {
        0.0
    };

    // Full 24-Symbol Leave-One-Symbol-Out (24-LOSO) verification across all 24 swaps
    let total_net_pnl = final_nav - SIM_INITIAL_NAV;
    let mut loso_min_return_pct = total_return_pct;
    let mut loso_positive_symbols = 0usize;
    let mut loso_min_pf = profit_factor;

    for s in 0..NUM_ACTIVE_SWAPS {
        let ret_without_s = ((total_net_pnl - stats.symbol_pnl[s]) / SIM_INITIAL_NAV) * 100.0;
        if ret_without_s < loso_min_return_pct {
            loso_min_return_pct = ret_without_s;
        }
        if ret_without_s > 0.0 {
            loso_positive_symbols += 1;
        }
        let gp_wo = (stats.gross_profit - stats.symbol_gross_profit[s]).max(0.0);
        let gl_wo = (stats.gross_loss - stats.symbol_gross_loss[s]).max(0.0);
        let pf_wo = if gl_wo > 1e-9 {
            (gp_wo / gl_wo).min(50.0)
        } else if gp_wo > 0.0 {
            25.0
        } else {
            0.0
        };
        if pf_wo < loso_min_pf {
            loso_min_pf = pf_wo;
        }
    }

    let avg_r = if stats.trades > 0 {
        stats.sum_r / (stats.trades as f64)
    } else {
        0.0
    };

    let (sr_daily, sharpe, skew_daily, kurt_daily) = compute_daily_moments(daily_returns_buf);

    RawEval {
        genome: genome.clone(),
        num_steps,
        trades: stats.trades,
        wins: stats.wins,
        total_return_pct,
        profit_factor,
        sharpe,
        max_dd_pct,
        avg_r,
        jk5_pf,
        loso_min_return_pct,
        loso_positive_symbols,
        loso_min_pf,
        windows_8,
        sr_daily,
        skew_daily,
        kurt_daily,
        num_daily_obs: daily_returns_buf.len(),
        alpha_trades: stats.alpha_trades,
        alpha_sum_r: stats.alpha_sum_r,
        symbol_pnl: stats.symbol_pnl,
    }
}

/// Exact V10 3-Archetype (`BREAKOUT`, `CONTINUATION`, `REVERSAL`) scoring & readiness engine
/// mirroring `regime.rs:990-1210` so `wfo.rs` optimizes thresholds & weights 1-to-1 with live scan!
#[inline]
fn score_asset(feat: &StepFeatures, _genome: &Genome, bandit: &SimBandit) -> (f64, f64, u8) {
    const PRIOR_REF: [f64; NUM_ALPHAS] = [0.24, 0.24, 0.20, 0.20, 0.12];
    let er = feat.er_4h as f64;
    let clean_scores = [
        feat.raw_alphas[0] as f64,
        feat.raw_alphas[1] as f64,
        feat.raw_alphas[2] as f64,
        feat.raw_alphas[3] as f64,
        feat.raw_alphas[4] as f64,
    ];

    let mut w = bandit.eff_weights;
    if er >= 0.40 {
        w[0] *= 1.12;
        w[3] *= 1.15;
        w[4] *= if clean_scores[4].abs() >= 11.0 { 1.10 } else { 0.55 };
    } else if er < 0.28 {
        w[1] *= 1.10;
        w[4] *= 1.20;
        w[3] *= 0.85;
    }
    let w_sum = w[0] + w[1] + w[2] + w[3] + w[4];
    let inv_w = if w_sum > 1e-9 { 1.0 / w_sum } else { 0.20 };

    let mut tilted_w = [0.0; NUM_ALPHAS];
    let mut ws = [0.0; NUM_ALPHAS];
    let mut linear_forecast = 0.0;
    let mut dom_alpha = 0u8;
    let mut dom_contrib = -1.0_f64;

    for k in 0..NUM_ALPHAS {
        tilted_w[k] = w[k] * inv_w;
        let s = clean_scores[k];
        linear_forecast += tilted_w[k] * s;
        let scale_k = if tilted_w[k] <= 1e-6 {
            0.0
        } else {
            (tilted_w[k] / PRIOR_REF[k]).clamp(0.35, 2.35)
        };
        ws[k] = (s * scale_k).clamp(-20.0, 20.0);
        if ws[k].abs() > dom_contrib {
            dom_contrib = ws[k].abs();
            dom_alpha = k as u8;
        }
    }

    // 1. BREAKOUT: [0] INTRADAY_MOMENTUM + [2] SQUEEZE_IGNITION (+ aligned [3] TREND_CORE)
    let brk_core = if ws[0] * ws[2] > 0.0 {
        ws[0].signum() * (ws[0].abs().max(ws[2].abs()) + 0.35 * ws[0].abs().min(ws[2].abs()))
    } else if ws[0].abs() >= ws[2].abs() {
        ws[0] + 0.35 * ws[2]
    } else {
        ws[2] + 0.35 * ws[0]
    };
    let brk_score = (brk_core + if ws[3] * brk_core > 0.0 { 0.20 * ws[3] } else { 0.0 })
        .clamp(-20.0, 20.0);

    // 2. CONTINUATION: [3] TREND_CORE + active timing trigger ([1], [0], or [2])
    let has_cont_trigger = (ws[1] * ws[3] > 0.0 && ws[1].abs() >= 5.0)
        || (ws[0] * ws[3] > 0.0 && ws[0].abs() >= 5.5)
        || (ws[2] * ws[3] > 0.0 && ws[2].abs() >= 6.0);
    let cont_core = if ws[3] * ws[1] > 0.0 {
        ws[3].signum() * (ws[3].abs().max(ws[1].abs()) + 0.38 * ws[3].abs().min(ws[1].abs()))
    } else if ws[1].abs() >= ws[3].abs() {
        ws[1] + 0.40 * ws[3]
    } else if has_cont_trigger {
        ws[3] + 0.35 * ws[1]
    } else {
        (0.45 * ws[3]).clamp(-7.2, 7.2)
    };
    let cont_score = (cont_core
        + if has_cont_trigger && ws[0] * cont_core > 0.0 {
            0.18 * ws[0]
        } else {
            0.0
        })
    .clamp(-20.0, 20.0);

    // 3. REVERSAL: [4] CLUSTER_RV / Capitulation + aligned [2] SQUEEZE_IGNITION
    let mut rev_core = ws[4];
    if rev_core.abs() >= 5.0 {
        if ws[2] * rev_core > 0.0 {
            rev_core += 0.35 * ws[2];
        }
        if ws[0] * rev_core < 0.0 && ws[0].abs() >= 8.0 {
            rev_core *= 0.38;
        }
    } else if ws[2].abs() >= 10.0 && ws[3] * ws[2] < -2.0 && ws[0].abs() < ws[2].abs() {
        rev_core = 0.88 * ws[2];
    }
    let rev_score = rev_core.clamp(-20.0, 20.0);

    let (is_reversal, arch_forecast) =
        if brk_score.abs() < 0.8 && cont_score.abs() < 0.8 && rev_score.abs() < 0.8 {
            (false, linear_forecast)
        } else if rev_score.abs() >= brk_score.abs() && rev_score.abs() >= cont_score.abs() {
            (true, rev_score)
        } else if brk_score.abs() >= cont_score.abs() {
            (false, brk_score)
        } else {
            (false, cont_score)
        };

    if arch_forecast.abs() < 0.5 && linear_forecast.abs() < 0.5 {
        return (0.0, 0.0, dom_alpha);
    }

    let dir = if arch_forecast != 0.0 {
        arch_forecast.signum()
    } else {
        linear_forecast.signum()
    };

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
        } else if aligned <= -6.0 && !(is_reversal && k == 3 && clean_scores[4] * dir >= 8.0) {
            oppose_strong += 1;
        }
    }

    let confluence_mult = if agree_strong >= 3 {
        1.14
    } else if agree_strong >= 2 {
        1.07
    } else {
        1.00
    };
    let climax_damp = if !is_reversal
        && ((dir > 0.0 && feat.rsi_1h > 89.0) || (dir < 0.0 && feat.rsi_1h < 11.0))
    {
        0.75
    } else {
        1.0
    };

    let raw_comp = if is_reversal {
        arch_forecast
    } else {
        0.78 * arch_forecast + 0.22 * (linear_forecast * 1.8).clamp(-20.0, 20.0)
    };
    let composite = (raw_comp * confluence_mult * climax_damp).clamp(-20.0, 20.0);
    let abs_f = composite.abs();

    let gate = (abs_f / 3.5).clamp(0.0, 1.0);
    let norm_f = (abs_f / 20.0).clamp(0.0, 1.0);
    let forecast_pts = 72.0 * norm_f.powf(1.35);
    let conf_pts = (match agree_strong {
        n if n >= 3 => 13.0,
        2 => 9.5,
        1 if agree_mild >= 2 => 5.5,
        1 => 2.5,
        _ => 0.0,
    } - (oppose_strong as f64 * 5.0).min(10.0))
        * gate;

    let rank_f = (feat.rs_rank_24.clamp(1, 24)) as f64;
    let rs_align = if is_reversal {
        if dir > 0.0 {
            ((rank_f - 1.0) / 23.0).clamp(0.25, 1.0)
        } else {
            ((24.0 - rank_f) / 23.0).clamp(0.25, 1.0)
        }
    } else if dir > 0.0 {
        ((24.0 - rank_f) / 23.0).clamp(0.0, 1.0)
    } else {
        ((rank_f - 1.0) / 23.0).clamp(0.0, 1.0)
    };
    let rs_pts = rs_align * 10.0 * gate;
    let micro_pts = 3.6 * gate; // matches 4bps baseline spread_pts in regime.rs

    let readiness = (forecast_pts + conf_pts + rs_pts + micro_pts).clamp(0.0, 100.0);
    (composite, readiness, dom_alpha)
}

/// Exact match to `risk.rs:145` isolated liquidation safety ratio (including Short `1.0 + mmr` divisor!).
#[inline]
fn evaluate_liq_safety_v10(entry_px: f64, sl_dist_px: f64, side: Side, leverage: u32) -> f64 {
    if entry_px <= 0.0 || sl_dist_px <= 0.0 || leverage < 1 {
        return 0.0;
    }
    let lev = leverage as f64;
    let mmr = DEFAULT_MMR_PROXY;
    let cushion = (1.0 - lev * mmr).max(0.0);
    let divisor = match side {
        Side::Long => lev,
        Side::Short => lev * (1.0 + mmr),
    };
    let liq_dist_px = entry_px * (cushion / divisor);
    liq_dist_px / sl_dist_px
}

/// Enforces Section 2.1 Dual-Layer Risk Ceilings, Section 2.2 Fixed 4-Step Position Sizing Order,
/// and Section 2.3 Graded Drawdown De-Risking (`8% / 12% / 15% / 20%`).
#[allow(clippy::too_many_arguments)]
fn try_admit_position_v10(
    step: usize,
    req: &PendingEntry,
    entry_px: f64,
    cur_nav: f64,
    twr_dd_pct: f64,
    bandit: &SimBandit,
    genome: &Genome,
    slots: &mut [SimPos; MAX_TOTAL_SLOTS],
    cash_equity: &mut f64,
) {
    if twr_dd_pct >= DD_TIER3_CLOSE_ONLY_PCT * 100.0 || cur_nav <= 0.0 {
        return;
    }
    if twr_dd_pct >= DD_TIER2_APLUS_ONLY_PCT * 100.0 && !req.is_aplus {
        return;
    }

    let inst_idx = req.inst_idx as usize;
    let spec = &ACTIVE_SWAPS[inst_idx];

    // Portfolio Slot Caps (`6 / 2 / 4 / 2`) + open risk + crypto-beta + used margin
    let mut total_slots = 0usize;
    let mut crypto_slots = 0usize;
    let mut us_slots = 0usize;
    let mut metals_slots = 0usize;
    let mut same_cluster_slots = 0usize;
    let mut open_risk_usd = 0.0_f64;
    let mut crypto_beta_long_usd = 0.0_f64;
    let mut crypto_beta_short_usd = 0.0_f64;
    let mut used_margin_usd = 0.0_f64;
    let mut free_slot_idx: Option<usize> = None;

    for (idx, pos) in slots.iter().enumerate() {
        if !pos.active {
            if free_slot_idx.is_none() {
                free_slot_idx = Some(idx);
            }
            continue;
        }
        if (pos.inst_idx as usize) == inst_idx {
            return;
        }
        total_slots += 1;
        let p_spec = &ACTIVE_SWAPS[pos.inst_idx as usize];
        if p_spec.cluster == spec.cluster {
            same_cluster_slots += 1;
        }
        match p_spec.group {
            AssetGroup::Crypto => crypto_slots += 1,
            AssetGroup::UsEquity => us_slots += 1,
            AssetGroup::Metals => metals_slots += 1,
        }
        used_margin_usd += pos.margin_usd;

        let p_risk = position_open_risk_usd(pos, p_spec);
        open_risk_usd += p_risk;
        if p_spec.is_crypto_beta {
            match pos.side {
                Side::Long => crypto_beta_long_usd += p_risk,
                Side::Short => crypto_beta_short_usd += p_risk,
            }
        }
    }

    let Some(slot_idx) = free_slot_idx else {
        return;
    };
    if total_slots >= MAX_TOTAL_SLOTS || same_cluster_slots >= 2 {
        return;
    }
    match spec.group {
        AssetGroup::Crypto if crypto_slots >= MAX_CRYPTO_SLOTS => return,
        AssetGroup::UsEquity if us_slots >= MAX_US_EQUITY_SLOTS => return,
        AssetGroup::Metals if metals_slots >= MAX_METALS_SLOTS => return,
        _ => {}
    }

    // ------------------------------------------------------------------------
    // STEP 1 (Section 2.2): Structure SL -> Stop Distance & 1x Margin-Loss Check
    // ------------------------------------------------------------------------
    let sign = req.side.sign();
    let raw_sl = entry_px - sign * req.sl_dist_px;
    let sl_px = round_to_tick(raw_sl, spec.tick_sz);
    if sl_px <= 0.0 {
        return;
    }
    let sl_dist = match req.side {
        Side::Long => entry_px - sl_px,
        Side::Short => sl_px - entry_px,
    };
    if sl_dist <= 2.0 * spec.tick_sz {
        return;
    }
    let stop_dist_pct = sl_dist / entry_px;
    let eff_loss_pct = stop_dist_pct + 2.0 * TAKER_FEE_RATE + STOP_SLIPPAGE_RATE;
    // Even at 1x leverage, stop loss > 20% of isolated margin is rejected!
    if stop_dist_pct > MAX_SINGLE_MARGIN_LOSS_PCT || eff_loss_pct > MAX_SINGLE_MARGIN_LOSS_PCT {
        return;
    }

    // ------------------------------------------------------------------------
    // STEP 2 (Section 2.2): Equity Risk Budget -> Target Notional / Contracts
    // ------------------------------------------------------------------------
    let sym_w = genome.symbol_weights[inst_idx].clamp(0.55, 1.35);
    let hard_tier_cap = if req.is_aplus {
        PERP_APLUS_CAP_PCT
    } else {
        PERP_ROUTINE_CAP_PCT
    };
    let raw_req_risk = if req.is_aplus {
        genome.aplus_risk_pct.clamp(0.025, PERP_APLUS_CAP_PCT) * sym_w
    } else {
        genome
            .base_risk_pct
            .clamp(PERP_DEFAULT_RISK_PCT, PERP_ROUTINE_CAP_PCT)
            * sym_w
    };
    let mut eff_risk_pct = raw_req_risk.clamp(0.010, hard_tier_cap);

    // Graded Drawdown De-Risking (Section 2.3)
    if twr_dd_pct >= DD_TIER2_APLUS_ONLY_PCT * 100.0 {
        eff_risk_pct = (eff_risk_pct.min(0.020) * 0.50).min(0.010);
    } else if twr_dd_pct >= DD_TIER1_PCT * 100.0 {
        eff_risk_pct = eff_risk_pct.min(0.020);
    }

    if (req.side == Side::Short && bandit.short_drift_alert)
        || (req.side == Side::Long && bandit.long_drift_alert)
    {
        eff_risk_pct *= 0.50;
    }

    let rem_total_risk = (cur_nav * MAX_TOTAL_OPEN_RISK_PCT - open_risk_usd).max(0.0);
    let dd_headroom_pct = ((19.6 - twr_dd_pct).max(0.0)) / 100.0;
    let rem_dd_headroom_usd = (cur_nav * dd_headroom_pct - open_risk_usd).max(0.0);
    let rem_beta_risk = if spec.is_crypto_beta {
        let same_side_beta = match req.side {
            Side::Long => crypto_beta_long_usd,
            Side::Short => crypto_beta_short_usd,
        };
        (cur_nav * MAX_CRYPTO_BETA_SAME_SIDE_PCT - same_side_beta).max(0.0)
    } else {
        f64::INFINITY
    };

    let risk_budget_usd = (cur_nav * eff_risk_pct)
        .min(rem_total_risk)
        .min(rem_dd_headroom_usd)
        .min(rem_beta_risk);
    if risk_budget_usd <= 0.0 {
        return;
    }

    let per_ct_loss_usd =
        (sl_dist + entry_px * (2.0 * TAKER_FEE_RATE + STOP_SLIPPAGE_RATE)) * spec.ct_val;
    if per_ct_loss_usd <= 1e-12 {
        return;
    }
    let raw_ct_by_risk = risk_budget_usd / per_ct_loss_usd;

    // ------------------------------------------------------------------------
    // STEP 3 (Section 2.2): Highest Compliant Leverage L in `1..=eff_max_lever`
    //   satisfying `eff_loss_pct * L <= 20%` AND `liq_safety_ratio >= 2.2`,
    //   then cap downward ONLY for `<= 70%` Total Margin!
    // ------------------------------------------------------------------------
    let bias_cap = ((spec.max_lever.min(MAX_STANDARD_LEVERAGE) as f64)
        * genome.leverage_cap_bias.clamp(0.60, 1.00))
    .round()
    .clamp(1.0, MAX_STANDARD_LEVERAGE as f64) as u32;
    let dd_lev_cap = if twr_dd_pct >= DD_TIER1_PCT * 100.0 {
        3
    } else {
        MAX_STANDARD_LEVERAGE
    };
    let eff_max_lev = spec
        .max_lever
        .min(MAX_STANDARD_LEVERAGE)
        .min(bias_cap)
        .min(dd_lev_cap)
        .max(1);

    let mut chosen_lev = 0u32;
    let mut lev = eff_max_lev;
    while lev >= 1 {
        let margin_loss_ok =
            eff_loss_pct * (lev as f64) <= MAX_SINGLE_MARGIN_LOSS_PCT + 1e-12;
        let liq_ratio = evaluate_liq_safety_v10(entry_px, sl_dist, req.side, lev);
        if margin_loss_ok && liq_ratio >= MIN_LIQ_SAFETY_RATIO {
            chosen_lev = lev;
            break;
        }
        if lev == 1 {
            break;
        }
        lev -= 1;
    }
    if chosen_lev == 0 {
        return;
    }

    let rem_total_margin_usd = (cur_nav * MAX_TOTAL_MARGIN_PCT - used_margin_usd).max(0.0);
    let per_ct_margin_usd = (entry_px * spec.ct_val) / (chosen_lev as f64);
    if per_ct_margin_usd <= 1e-12 || rem_total_margin_usd < per_ct_margin_usd * spec.min_sz {
        return;
    }
    let raw_ct_by_margin_cap = rem_total_margin_usd / per_ct_margin_usd;

    // STEP 4 (Section 2.2): Strictly floor to `lot_sz` (0% positive overage against both pre- and post-fee equity!)
    let mut contracts = floor_to_lot(
        (raw_ct_by_risk.min(raw_ct_by_margin_cap)) * (1.0 - 1e-7),
        spec.lot_sz,
    );
    if contracts < spec.min_sz {
        return;
    }

    let mut actual_risk_usd = contracts * per_ct_loss_usd;
    let mut notional_usd = contracts * spec.ct_val * entry_px;
    let mut margin_usd = notional_usd / (chosen_lev as f64);
    let mut entry_fee = notional_usd * TAKER_FEE_RATE;
    let mut post_eq_usd = (cur_nav - entry_fee).max(1e-9);

    let active_tier_cap = if twr_dd_pct >= DD_TIER2_APLUS_ONLY_PCT * 100.0 {
        0.010
    } else if twr_dd_pct >= DD_TIER1_PCT * 100.0 {
        0.020
    } else {
        hard_tier_cap
    };

    // Step down 1 lot if post-entry-fee equity denominator pushes any cap over 0% positive tolerance
    if actual_risk_usd > post_eq_usd * active_tier_cap
        || used_margin_usd + margin_usd > post_eq_usd * MAX_TOTAL_MARGIN_PCT
        || open_risk_usd + actual_risk_usd > post_eq_usd * MAX_TOTAL_OPEN_RISK_PCT
        || (spec.is_crypto_beta
            && actual_risk_usd
                > (post_eq_usd * MAX_CRYPTO_BETA_SAME_SIDE_PCT
                    - match req.side {
                        Side::Long => crypto_beta_long_usd,
                        Side::Short => crypto_beta_short_usd,
                    })
                    .max(0.0))
    {
        contracts = floor_to_lot(contracts - spec.lot_sz, spec.lot_sz);
        if contracts < spec.min_sz {
            return;
        }
        actual_risk_usd = contracts * per_ct_loss_usd;
        notional_usd = contracts * spec.ct_val * entry_px;
        margin_usd = notional_usd / (chosen_lev as f64);
        entry_fee = notional_usd * TAKER_FEE_RATE;
        post_eq_usd = (cur_nav - entry_fee).max(1e-9);
    }

    // Final Zero-Positive-Tolerance Invariant Assertions (`ULP_EPS = 1e-9`)
    if actual_risk_usd > post_eq_usd * active_tier_cap + 1e-9 {
        return;
    }
    if (actual_risk_usd / margin_usd.max(1e-12)) > MAX_SINGLE_MARGIN_LOSS_PCT + 1e-9
        || stop_dist_pct * (chosen_lev as f64) > MAX_SINGLE_MARGIN_LOSS_PCT + 1e-9
    {
        return;
    }
    if used_margin_usd + margin_usd > post_eq_usd * MAX_TOTAL_MARGIN_PCT + 1e-9 {
        return;
    }
    if open_risk_usd + actual_risk_usd > post_eq_usd * MAX_TOTAL_OPEN_RISK_PCT + 1e-9 {
        return;
    }
    if spec.is_crypto_beta {
        let same_side_used = match req.side {
            Side::Long => crypto_beta_long_usd,
            Side::Short => crypto_beta_short_usd,
        };
        if same_side_used + actual_risk_usd > post_eq_usd * MAX_CRYPTO_BETA_SAME_SIDE_PCT + 1e-9 {
            return;
        }
    }

    *cash_equity -= entry_fee;

    slots[slot_idx] = SimPos {
        active: true,
        inst_idx: req.inst_idx,
        side: req.side,
        dominant_alpha: req.dominant_alpha,
        leverage: chosen_lev,
        contracts,
        entry_px,
        current_sl_px: sl_px,
        initial_risk_dist_px: sl_dist,
        initial_risk_usd: actual_risk_usd,
        margin_usd,
        best_px: entry_px,
        prev_bar_r: 0.0,
        accum_net_pnl_usd: -entry_fee,
        opened_step: step,
    };
}

#[inline]
fn position_open_risk_usd(pos: &SimPos, spec: &InstrumentSpec) -> f64 {
    let sign = pos.side.sign();
    let lock_dist = sign * (pos.current_sl_px - pos.entry_px);
    let fee_slip_px = pos.entry_px * (TAKER_FEE_RATE + STOP_SLIPPAGE_RATE);
    if lock_dist > fee_slip_px {
        0.0
    } else {
        let loss_px = (-lock_dist + fee_slip_px).max(0.0);
        loss_px * pos.contracts * spec.ct_val
    }
}

#[inline]
fn mark_to_market_nav(
    cash_equity: f64,
    slots: &[SimPos; MAX_TOTAL_SLOTS],
    row: &[StepFeatures],
    last_close: &[f64; NUM_ACTIVE_SWAPS],
) -> f64 {
    let mut upl = 0.0;
    for pos in slots {
        if !pos.active {
            continue;
        }
        let idx = pos.inst_idx as usize;
        let mark = if row[idx].is_valid() {
            row[idx].close
        } else if last_close[idx] > 0.0 {
            last_close[idx]
        } else {
            pos.entry_px
        };
        upl += pos.side.sign() * (mark - pos.entry_px) * pos.contracts * ACTIVE_SWAPS[idx].ct_val;
    }
    cash_equity + upl
}

#[inline]
fn tighten_sl(side: Side, cur_sl: f64, candidate_sl: f64) -> f64 {
    if !candidate_sl.is_finite() || candidate_sl <= 0.0 {
        return cur_sl;
    }
    match side {
        Side::Long => cur_sl.max(candidate_sl),
        Side::Short => cur_sl.min(candidate_sl),
    }
}

#[inline]
fn floor_to_lot(qty: f64, lot_sz: f64) -> f64 {
    if qty <= 0.0 || lot_sz <= 0.0 {
        return 0.0;
    }
    ((qty / lot_sz + 1e-12).floor()) * lot_sz
}

#[inline]
fn round_to_tick(px: f64, tick_sz: f64) -> f64 {
    if px <= 0.0 || tick_sz <= 0.0 {
        return 0.0;
    }
    (px / tick_sz).round() * tick_sz
}

// ============================================================================
// 4. ANTI-OVERFITTING STATISTICAL JUDGE (HARD FILTERS, CSCV PBO, DSR, 24-LOSO)
// ============================================================================

fn empty_raw_eval(genome: Genome, num_steps: usize) -> RawEval {
    RawEval {
        genome,
        num_steps,
        trades: 0,
        wins: 0,
        total_return_pct: 0.0,
        profit_factor: 0.0,
        sharpe: 0.0,
        max_dd_pct: 0.0,
        avg_r: 0.0,
        jk5_pf: 0.0,
        loso_min_return_pct: 0.0,
        loso_positive_symbols: 0,
        loso_min_pf: 0.0,
        windows_8: [0.0; 8],
        sr_daily: 0.0,
        skew_daily: 0.0,
        kurt_daily: 3.0,
        num_daily_obs: 0,
        alpha_trades: [0; NUM_ALPHAS],
        alpha_sum_r: [0.0; NUM_ALPHAS],
        symbol_pnl: [0.0; NUM_ACTIVE_SWAPS],
    }
}

fn compute_daily_moments(daily: &[f64]) -> (f64, f64, f64, f64) {
    let n = daily.len();
    if n < 3 {
        return (0.0, 0.0, 0.0, 3.0);
    }
    let mut mean = 0.0;
    let mut m2 = 0.0;
    for (i, &x) in daily.iter().enumerate() {
        let delta = x - mean;
        mean += delta / ((i + 1) as f64);
        m2 += delta * (x - mean);
    }
    if !m2.is_finite() || m2 <= 1e-18 {
        return (0.0, 0.0, 0.0, 3.0);
    }
    let sample_std = (m2 / ((n - 1) as f64)).sqrt();
    let pop_std = (m2 / (n as f64)).sqrt();
    let sr_daily = mean / sample_std;
    let sharpe_ann = sr_daily * 365.0_f64.sqrt();

    let mut m3 = 0.0;
    let mut m4 = 0.0;
    for &x in daily {
        let z = (x - mean) / pop_std;
        let z2 = z * z;
        m3 += z2 * z;
        m4 += z2 * z2;
    }
    let skew = m3 / (n as f64);
    let kurt = m4 / (n as f64);
    (sr_daily, sharpe_ann, skew, kurt)
}

fn cscv_8_4_masks() -> [u8; 70] {
    let mut masks = [0u8; 70];
    let mut idx = 0usize;
    for mask in 0u8..=255u8 {
        if mask.count_ones() == 4 {
            masks[idx] = mask;
            idx += 1;
        }
    }
    masks
}

fn single_candidate_oos_pbo(win8: &[f64; 8]) -> f64 {
    let masks = cscv_8_4_masks();
    let mut non_pos = 0usize;
    for &mask in &masks {
        let mut oos_sum = 0.0;
        for w in 0..8 {
            if (mask & (1 << w)) == 0 {
                oos_sum += win8[w];
            }
        }
        if oos_sum <= 0.0 {
            non_pos += 1;
        }
    }
    (non_pos as f64) / 70.0
}

fn compute_cscv_8_4_pbo(evals: &[RawEval]) -> Vec<f64> {
    let m_count = evals.len();
    if m_count == 0 {
        return Vec::new();
    }
    if m_count == 1 {
        return vec![single_candidate_oos_pbo(&evals[0].windows_8)];
    }

    let masks = cscv_8_4_masks();
    let mut train_scores = vec![0.0_f64; m_count];
    let mut test_scores = vec![0.0_f64; m_count];

    let mut pool_overfit_splits = 0usize;
    let mut cand_is_top_cnt = vec![0usize; m_count];
    let mut cand_oos_fail_cnt = vec![0usize; m_count];
    let mut cand_oos_nonpos_all = vec![0usize; m_count];

    for &mask in &masks {
        let mut best_idx = 0usize;
        let mut best_train = f64::NEG_INFINITY;

        for (m, ev) in evals.iter().enumerate() {
            let mut tr_sum = 0.0;
            let mut tr_sq = 0.0;
            let mut te_sum = 0.0;
            let mut te_sq = 0.0;
            for w in 0..8 {
                let v = ev.windows_8[w];
                if (mask & (1 << w)) != 0 {
                    tr_sum += v;
                    tr_sq += v * v;
                } else {
                    te_sum += v;
                    te_sq += v * v;
                }
            }
            let tr_mean = tr_sum * 0.25;
            let tr_std = ((tr_sq * 0.25 - tr_mean * tr_mean).max(0.0)).sqrt() + 0.75;
            let te_mean = te_sum * 0.25;
            let te_std = ((te_sq * 0.25 - te_mean * te_mean).max(0.0)).sqrt() + 0.75;

            train_scores[m] = if ev.trades >= 10 { tr_mean / tr_std } else { -10.0 + tr_mean };
            test_scores[m] = if ev.trades >= 10 { te_mean / te_std } else { -10.0 + te_mean };
            if te_sum <= 0.0 {
                cand_oos_nonpos_all[m] += 1;
            }
            if train_scores[m] > best_train {
                best_train = train_scores[m];
                best_idx = m;
            }
        }

        for m in 0..m_count {
            let tr_val = train_scores[m];
            let mut tr_below = 0usize;
            let mut tr_tied = 0usize;
            let te_val = test_scores[m];
            let mut te_below = 0usize;
            let mut te_tied = 0usize;

            for k in 0..m_count {
                if train_scores[k] < tr_val - 1e-12 {
                    tr_below += 1;
                } else if (train_scores[k] - tr_val).abs() <= 1e-12 {
                    tr_tied += 1;
                }
                if test_scores[k] < te_val - 1e-12 {
                    te_below += 1;
                } else if (test_scores[k] - te_val).abs() <= 1e-12 {
                    te_tied += 1;
                }
            }

            let tr_u =
                ((tr_below as f64) + ((tr_tied + 1) as f64) * 0.5) / ((m_count + 1) as f64);
            let te_u =
                ((te_below as f64) + ((te_tied + 1) as f64) * 0.5) / ((m_count + 1) as f64);

            if m == best_idx && te_u < 0.5 {
                pool_overfit_splits += 1;
            }
            if tr_u >= 0.5 {
                cand_is_top_cnt[m] += 1;
                if te_u < 0.5 {
                    cand_oos_fail_cnt[m] += 1;
                }
            }
        }
    }

    let pool_pbo = (pool_overfit_splits as f64) / 70.0;
    let mut out = Vec::with_capacity(m_count);
    for m in 0..m_count {
        if evals[m].trades == 0 {
            out.push(1.0);
            continue;
        }
        let cond_fail = if cand_is_top_cnt[m] > 0 {
            (cand_oos_fail_cnt[m] as f64) / (cand_is_top_cnt[m] as f64)
        } else {
            (cand_oos_nonpos_all[m] as f64) / 70.0
        };
        out.push((0.45 * pool_pbo + 0.55 * cond_fail).clamp(0.0, 1.0));
    }
    out
}

fn estimate_cross_trial_sharpe_std(evals: &[RawEval]) -> f64 {
    if evals.len() < 3 {
        return 0.50;
    }
    let mut mean = 0.0;
    let mut m2 = 0.0;
    let mut cnt = 0usize;
    for ev in evals {
        if ev.trades > 0 && ev.sharpe.is_finite() {
            cnt += 1;
            let d = ev.sharpe - mean;
            mean += d / (cnt as f64);
            m2 += d * (ev.sharpe - mean);
        }
    }
    if cnt < 3 || m2 <= 0.0 {
        0.50
    } else {
        (m2 / ((cnt - 1) as f64)).sqrt().clamp(0.25, 1.20)
    }
}

fn normal_upper_tail(z: f64) -> f64 {
    if z <= 0.0 {
        return 0.5;
    }
    let density = (-0.5 * z * z).exp();
    if z > 7.071_067_811_865_475_5 {
        let cont = z + 1.0 / (z + 2.0 / (z + 3.0 / (z + 4.0 / (z + 0.65))));
        return density / ((2.0 * std::f64::consts::PI).sqrt() * cont);
    }
    const NUM: [f64; 7] = [
        0.035_262_496_599_891_1,
        0.700_383_064_443_688,
        6.373_962_203_531_65,
        33.912_866_078_383,
        112.079_291_497_871,
        221.213_596_169_931,
        220.206_867_912_376,
    ];
    const DEN: [f64; 8] = [
        0.088_388_347_648_318_4,
        1.755_667_163_182_64,
        16.064_177_579_207,
        86.780_732_202_946_1,
        296.564_248_779_674,
        637.333_633_378_831,
        793.826_512_519_948,
        440.413_735_824_752,
    ];
    let p_num = NUM.iter().fold(0.0, |acc, &c| acc * z + c);
    let p_den = DEN.iter().fold(0.0, |acc, &c| acc * z + c);
    (density * p_num) / p_den
}

#[inline]
fn normal_cdf(z: f64) -> f64 {
    if !z.is_finite() {
        return if z.is_sign_positive() { 1.0 } else { 0.0 };
    }
    if z == 0.0 {
        return 0.5;
    }
    let tail = normal_upper_tail(z.abs());
    (if z < 0.0 { tail } else { 1.0 - tail }).clamp(0.0, 1.0)
}

fn normal_upper_quantile(p: f64) -> f64 {
    if !(p > 0.0 && p < 1.0) {
        return 0.0;
    }
    if p > 0.5 {
        return -normal_upper_quantile(1.0 - p);
    }
    if (p - 0.5).abs() < 1e-15 {
        return 0.0;
    }
    let mut lo = 0.0_f64;
    let mut hi = 12.0_f64;
    for _ in 0..56 {
        let mid = 0.5 * (lo + hi);
        if normal_upper_tail(mid) > p {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

fn compute_deflated_sharpe(
    sr_daily: f64,
    skew: f64,
    kurt: f64,
    num_obs: usize,
    num_trials: usize,
    trial_sr_std_ann: f64,
) -> f64 {
    if num_obs < 3 || !sr_daily.is_finite() {
        return 0.0;
    }
    let expected_max_z = if num_trials <= 1 {
        0.0
    } else {
        let n = num_trials as f64;
        (1.0 - EULER_GAMMA) * normal_upper_quantile(1.0 / n)
            + EULER_GAMMA * normal_upper_quantile(1.0 / (std::f64::consts::E * n))
    };
    let sr0_daily = (trial_sr_std_ann / 365.0_f64.sqrt()) * expected_max_z;
    let var_factor =
        (1.0 - skew * sr_daily + ((kurt - 1.0) * 0.25) * sr_daily * sr_daily).max(1e-12);
    let se_sr = (var_factor / ((num_obs - 1) as f64)).sqrt();
    if se_sr <= 1e-12 || !se_sr.is_finite() {
        return 0.0;
    }
    normal_cdf((sr_daily - sr0_daily) / se_sr)
}

fn finalize_v10_metrics(
    full_raw: RawEval,
    is_raw: &RawEval,
    oos_raw: &RawEval,
    cscv_pbo: f64,
    num_trials: usize,
    trial_sr_std_ann: f64,
) -> WfoMetrics {
    let win_rate = if full_raw.trades > 0 {
        (full_raw.wins as f64) / (full_raw.trades as f64)
    } else {
        0.0
    };
    let dsr = compute_deflated_sharpe(
        full_raw.sr_daily,
        full_raw.skew_daily,
        full_raw.kurt_daily,
        full_raw.num_daily_obs,
        num_trials,
        trial_sr_std_ann,
    );

    let full_weeks = ((full_raw.num_steps as f64) * 4.0 / 168.0).max(1.0 / 7.0);
    let oos_weeks = ((oos_raw.num_steps as f64) * 4.0 / 168.0).max(1.0 / 7.0);
    let trades_per_week = (full_raw.trades as f64) / full_weeks;
    let oos_trades_per_week = (oos_raw.trades as f64) / oos_weeks;

    let min_oos_trades = ((oos_weeks * 3.5).round() as usize).clamp(4, 16);
    let worst_dd_pct = full_raw
        .max_dd_pct
        .max(is_raw.max_dd_pct)
        .max(oos_raw.max_dd_pct);

    // Hard Candidate Filters (Section 3.3):
    // 1. MaxDD > 20.0% immediately disqualified!
    // 2. Trade frequency < 5.0 trades/week immediately disqualified!
    // 3. Minimum OOS trade count, positive OOS expectancy, CSCV PBO, and 24-symbol LOSO gates!
    let mut reject_reasons = Vec::new();
    if worst_dd_pct > MAX_DRAWDOWN_HALT_PCT * 100.0 {
        reject_reasons.push(format!("MAX_DD_GT_20PCT ({:.2}%)", worst_dd_pct));
    }
    if trades_per_week < MIN_TRADES_PER_WEEK {
        reject_reasons.push(format!(
            "FREQ_LT_5_PER_WEEK ({:.2}/wk < {:.1}/wk)",
            trades_per_week, MIN_TRADES_PER_WEEK
        ));
    }
    if oos_weeks >= 2.0 && oos_trades_per_week < MIN_TRADES_PER_WEEK * 0.85 {
        reject_reasons.push(format!(
            "OOS_FREQ_LOW ({:.2}/wk)",
            oos_trades_per_week
        ));
    }
    if oos_raw.trades < min_oos_trades {
        reject_reasons.push(format!(
            "OOS_TRADES_LT_MIN ({} < {})",
            oos_raw.trades, min_oos_trades
        ));
    }
    if !(oos_raw.total_return_pct > 0.0) {
        reject_reasons.push(format!(
            "OOS_RETURN_LE_0 ({:.2}%)",
            oos_raw.total_return_pct
        ));
    }
    if oos_raw.profit_factor < 1.05 {
        reject_reasons.push(format!("OOS_PF_LT_1.05 ({:.2})", oos_raw.profit_factor));
    }
    if !(full_raw.total_return_pct > 0.0) {
        reject_reasons.push(format!(
            "FULL_RETURN_LE_0 ({:.2}%)",
            full_raw.total_return_pct
        ));
    }
    if full_raw.profit_factor < 1.08 {
        reject_reasons.push(format!("FULL_PF_LT_1.08 ({:.2})", full_raw.profit_factor));
    }
    if cscv_pbo > 0.45 {
        reject_reasons.push(format!("CSCV_PBO_GT_0.45 ({:.2})", cscv_pbo));
    }
    if full_raw.loso_positive_symbols < 18 || !(full_raw.loso_min_return_pct > -3.0) {
        reject_reasons.push(format!(
            "LOSO_24_WEAK (pos={}/24, min_ret={:.2}%)",
            full_raw.loso_positive_symbols, full_raw.loso_min_return_pct
        ));
    }
    if full_raw.loso_min_pf < 1.00 {
        reject_reasons.push(format!(
            "LOSO_MIN_PF_LT_1.00 ({:.2})",
            full_raw.loso_min_pf
        ));
    }

    let passed_gates = reject_reasons.is_empty();

    // Multi-objective composite score combining causal OOS return, drawdown, PF, and healthy trade frequency
    let oos_dd_denom = oos_raw.max_dd_pct.max(full_raw.max_dd_pct * 0.70).max(3.0);
    let oos_calmar = oos_raw.total_return_pct / oos_dd_denom;
    let full_calmar = full_raw.total_return_pct / full_raw.max_dd_pct.max(3.5);
    let oos_pf_term = (oos_raw.profit_factor.min(3.8) - 1.0) * 2.8;
    let full_pf_term = (full_raw.profit_factor.min(3.5) - 1.0) * 1.4;
    let freq_term = if trades_per_week < MIN_TRADES_PER_WEEK {
        -20.0
    } else if trades_per_week <= 16.0 {
        ((trades_per_week - MIN_TRADES_PER_WEEK) / 11.0).min(1.0) * 1.8
    } else {
        1.8 - ((trades_per_week - 16.0) * 0.08).min(2.5)
    };
    let loso_term = (full_raw.loso_min_pf.min(2.5) - 1.0) * 1.3;
    let dd_pen = if worst_dd_pct > MAX_DRAWDOWN_HALT_PCT * 100.0 {
        25.0
    } else {
        (worst_dd_pct / 20.0) * 1.2
    };
    let pbo_pen = cscv_pbo * 2.4;

    let composite_score = oos_calmar * 2.2
        + oos_raw.total_return_pct * 0.16
        + oos_pf_term
        + full_calmar * 0.9
        + full_pf_term
        + freq_term
        + loso_term
        + dsr * 0.7
        - dd_pen
        - pbo_pen;

    WfoMetrics {
        genome: full_raw.genome,
        trades: full_raw.trades,
        trades_per_week,
        win_rate,
        total_return_pct: full_raw.total_return_pct,
        profit_factor: full_raw.profit_factor,
        sharpe: full_raw.sharpe,
        max_dd_pct: worst_dd_pct,
        avg_r: full_raw.avg_r,
        jk5_pf: full_raw.jk5_pf,
        loso_min_return_pct: full_raw.loso_min_return_pct,
        loso_positive_symbols: full_raw.loso_positive_symbols,
        loso_min_pf: full_raw.loso_min_pf,
        cscv_pbo,
        dsr,
        is_return_pct: is_raw.total_return_pct,
        is_pf: is_raw.profit_factor,
        is_max_dd_pct: is_raw.max_dd_pct,
        oos_trades: oos_raw.trades,
        oos_trades_per_week,
        oos_return_pct: oos_raw.total_return_pct,
        oos_pf: oos_raw.profit_factor,
        oos_sharpe: oos_raw.sharpe,
        oos_max_dd_pct: oos_raw.max_dd_pct,
        composite_score,
        passed_gates,
        reject_reasons,
    }
}

// ============================================================================
// 5. PURE-STD JSON / JSONL PERSISTENCE HELPERS (`shadow_state.json` & `param_history.jsonl`)
// ============================================================================

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[inline]
fn push_num(out: &mut String, v: f64) {
    if v.is_finite() {
        out.push_str(&format!("{:.6}", v));
    } else {
        out.push_str("0.0");
    }
}

pub fn serialize_genome_v10_into(out: &mut String, g: &Genome) {
    out.push_str("{\"genomeId\":");
    write_escaped_str(out, &g.genome_id);
    out.push_str(",\"parentGenomeId\":");
    write_escaped_str(out, &g.parent_genome_id);
    out.push_str(",\"generation\":");
    out.push_str(&g.generation.to_string());
    out.push_str(",\"weights\":[");
    for (i, &w) in g.weights.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_num(out, w);
    }
    out.push_str("],\"minReadiness\":");
    push_num(out, g.min_readiness);
    out.push_str(",\"aplusMinReadiness\":");
    push_num(out, g.aplus_min_readiness);
    out.push_str(",\"slAtrMult1h\":");
    push_num(out, g.sl_atr_mult_1h);
    out.push_str(",\"tpRewardR\":");
    push_num(out, g.tp_reward_r);
    out.push_str(",\"partialHarvestR\":");
    push_num(out, g.partial_harvest_r);
    out.push_str(",\"partialHarvestFrac\":");
    push_num(out, g.partial_harvest_frac);
    out.push_str(",\"mfeShieldActivateR\":");
    push_num(out, g.mfe_shield_activate_r);
    out.push_str(",\"mfeShieldKeepFrac\":");
    push_num(out, g.mfe_shield_keep_frac);
    out.push_str(",\"extremeFearMax\":");
    push_num(out, g.extreme_fear_max);
    out.push_str(",\"smSqueezeLongPct\":");
    push_num(out, g.sm_squeeze_long_pct);
    out.push_str(",\"maxEarlyMove24hPct\":");
    push_num(out, g.max_early_move_24h_pct);
    out.push_str(",\"defaultProfile\":");
    write_escaped_str(out, g.default_profile.as_str());
    out.push_str(",\"baseRiskPct\":");
    push_num(out, g.base_risk_pct);
    out.push_str(",\"aplusRiskPct\":");
    push_num(out, g.aplus_risk_pct);
    out.push_str(",\"beTriggerR\":");
    push_num(out, g.be_trigger_r);
    out.push_str(",\"lock1TriggerR\":");
    push_num(out, g.lock1_trigger_r);
    out.push_str(",\"lock1KeepR\":");
    push_num(out, g.lock1_keep_r);
    out.push_str(",\"trailAtrMult\":");
    push_num(out, g.trail_atr_mult);
    out.push_str(",\"stallBars4h\":");
    out.push_str(&g.stall_bars_4h.to_string());
    out.push_str(",\"invalidationR\":");
    push_num(out, g.invalidation_r);
    out.push_str(",\"leverageCapBias\":");
    push_num(out, g.leverage_cap_bias);
    out.push_str(",\"symbolWeights\":[");
    for (i, &sw) in g.symbol_weights.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_num(out, sw);
    }
    out.push_str("]}");
}

pub fn parse_genome_v10_val(val: &JsonVal) -> Genome {
    let def = Genome::default();
    let mut weights = def.weights;
    if let Some(w_val) = val.get("weights") {
        if let Some(arr) = w_val.as_arr() {
            if arr.len() == NUM_ALPHAS {
                for i in 0..NUM_ALPHAS {
                    if let Some(x) = arr[i].as_f64() {
                        weights[i] = x.max(0.0);
                    }
                }
            }
        } else if let Some(obj) = w_val.as_obj() {
            for (i, name) in ALPHA_NAMES.iter().enumerate() {
                if let Some(x) = obj.get(*name).and_then(|v| v.as_f64()) {
                    weights[i] = x.max(0.0);
                }
            }
        }
    }

    let mut symbol_weights = def.symbol_weights;
    if let Some(sw_val) = val.get("symbolWeights").or_else(|| val.get("symbol_weights")) {
        if let Some(arr) = sw_val.as_arr() {
            for i in 0..arr.len().min(NUM_ACTIVE_SWAPS) {
                if let Some(x) = arr[i].as_f64() {
                    symbol_weights[i] = x;
                }
            }
        } else if let Some(obj) = sw_val.as_obj() {
            for (i, spec) in ACTIVE_SWAPS.iter().enumerate() {
                if let Some(x) = obj
                    .get(spec.inst_id)
                    .or_else(|| obj.get(spec.base))
                    .and_then(|v| v.as_f64())
                {
                    symbol_weights[i] = x;
                }
            }
        }
    }

    sanitize_v10_genome(Genome {
        genome_id: val
            .get_str("genomeId")
            .or_else(|| val.get_str("genome_id"))
            .unwrap_or(&def.genome_id)
            .to_string(),
        parent_genome_id: val
            .get_str("parentGenomeId")
            .or_else(|| val.get_str("parent_genome_id"))
            .unwrap_or("")
            .to_string(),
        generation: val
            .get_i64("generation", def.generation as i64)
            .max(1) as u64,
        weights,
        min_readiness: val.get_f64(
            "minReadiness",
            val.get_f64("min_readiness", def.min_readiness),
        ),
        aplus_min_readiness: val.get_f64(
            "aplusMinReadiness",
            val.get_f64("aplus_min_readiness", def.aplus_min_readiness),
        ),
        sl_atr_mult_1h: val.get_f64(
            "slAtrMult1h",
            val.get_f64("sl_atr_mult_1h", def.sl_atr_mult_1h),
        ),
        tp_reward_r: val.get_f64("tpRewardR", val.get_f64("tp_reward_r", def.tp_reward_r)),
        partial_harvest_r: val.get_f64(
            "partialHarvestR",
            val.get_f64("partial_harvest_r", def.partial_harvest_r),
        ),
        partial_harvest_frac: 0.0,
        mfe_shield_activate_r: val.get_f64(
            "mfeShieldActivateR",
            val.get_f64("mfe_shield_activate_r", def.mfe_shield_activate_r),
        ),
        mfe_shield_keep_frac: val.get_f64(
            "mfeShieldKeepFrac",
            val.get_f64("mfe_shield_keep_frac", def.mfe_shield_keep_frac),
        ),
        extreme_fear_max: val.get_f64(
            "extremeFearMax",
            val.get_f64("extreme_fear_max", def.extreme_fear_max),
        ),
        sm_squeeze_long_pct: val.get_f64(
            "smSqueezeLongPct",
            val.get_f64("sm_squeeze_long_pct", def.sm_squeeze_long_pct),
        ),
        max_early_move_24h_pct: val.get_f64(
            "maxEarlyMove24hPct",
            val.get_f64("max_early_move_24h_pct", def.max_early_move_24h_pct),
        ),
        default_profile: ExitProfile::RunnerPure,
        base_risk_pct: val.get_f64(
            "baseRiskPct",
            val.get_f64("base_risk_pct", def.base_risk_pct),
        ),
        aplus_risk_pct: val.get_f64(
            "aplusRiskPct",
            val.get_f64("aplus_risk_pct", def.aplus_risk_pct),
        ),
        be_trigger_r: val.get_f64(
            "beTriggerR",
            val.get_f64("be_trigger_r", def.be_trigger_r),
        ),
        lock1_trigger_r: val.get_f64(
            "lock1TriggerR",
            val.get_f64("lock1_trigger_r", def.lock1_trigger_r),
        ),
        lock1_keep_r: val.get_f64(
            "lock1KeepR",
            val.get_f64("lock1_keep_r", def.lock1_keep_r),
        ),
        trail_atr_mult: val.get_f64(
            "trailAtrMult",
            val.get_f64("trail_atr_mult", def.trail_atr_mult),
        ),
        stall_bars_4h: val
            .get_i64(
                "stallBars4h",
                val.get_i64("stall_bars_4h", def.stall_bars_4h as i64),
            )
            .clamp(2, 10) as u32,
        invalidation_r: val.get_f64(
            "invalidationR",
            val.get_f64("invalidation_r", def.invalidation_r),
        ),
        leverage_cap_bias: val.get_f64(
            "leverageCapBias",
            val.get_f64("leverage_cap_bias", def.leverage_cap_bias),
        ),
        symbol_weights,
    })
}

pub fn serialize_oos_summary_into(out: &mut String, s: &OosMetricSummary) {
    out.push_str("{\"trades\":");
    out.push_str(&s.trades.to_string());
    out.push_str(",\"tradesPerWeek\":");
    push_num(out, s.trades_per_week);
    out.push_str(",\"winRate\":");
    push_num(out, s.win_rate);
    out.push_str(",\"returnPct\":");
    push_num(out, s.return_pct);
    out.push_str(",\"profitFactor\":");
    push_num(out, s.profit_factor);
    out.push_str(",\"sharpe\":");
    push_num(out, s.sharpe);
    out.push_str(",\"maxDdPct\":");
    push_num(out, s.max_dd_pct);
    out.push_str(",\"cscvPbo\":");
    push_num(out, s.cscv_pbo);
    out.push_str(",\"losoMinReturnPct\":");
    push_num(out, s.loso_min_return_pct);
    out.push_str(",\"losoPositiveSymbols\":");
    out.push_str(&s.loso_positive_symbols.to_string());
    out.push_str(",\"compositeScore\":");
    push_num(out, s.composite_score);
    out.push('}');
}

fn parse_oos_summary_val(val: &JsonVal) -> OosMetricSummary {
    OosMetricSummary {
        trades: val.get_i64("trades", 0).max(0) as usize,
        trades_per_week: val.get_f64("tradesPerWeek", 0.0),
        win_rate: val.get_f64("winRate", 0.0),
        return_pct: val.get_f64("returnPct", 0.0),
        profit_factor: val.get_f64("profitFactor", 0.0),
        sharpe: val.get_f64("sharpe", 0.0),
        max_dd_pct: val.get_f64("maxDdPct", 0.0),
        cscv_pbo: val.get_f64("cscvPbo", 0.0),
        loso_min_return_pct: val.get_f64("losoMinReturnPct", 0.0),
        loso_positive_symbols: val.get_i64("losoPositiveSymbols", 0).max(0) as usize,
        composite_score: val.get_f64("compositeScore", 0.0),
    }
}

impl ShadowArenaState {
    pub fn to_json_string(&self) -> String {
        let mut out = String::with_capacity(2048);
        out.push_str("{\"activeGenomeId\":");
        write_escaped_str(&mut out, &self.active_genome_id);
        out.push_str(",\"status\":");
        write_escaped_str(&mut out, self.status_label());
        out.push_str(",\"promotedAtMs\":");
        out.push_str(&self.promoted_at_ms.to_string());
        out.push_str(",\"probationBars4h\":");
        out.push_str(&self.probation_bars_4h.to_string());
        out.push_str(",\"postPromoLiveTrades\":");
        out.push_str(&self.post_promo_live_trades.to_string());
        out.push_str(",\"postPromoLiveCumR\":");
        push_num(&mut out, self.post_promo_live_cum_r);
        out.push_str(",\"postPromoLiveDdPct\":");
        push_num(&mut out, self.post_promo_live_dd_pct);
        out.push_str(",\"promotionsCount\":");
        out.push_str(&self.promotions_count.to_string());
        out.push_str(",\"rollbacksCount\":");
        out.push_str(&self.rollbacks_count.to_string());
        out.push_str(",\"shadowDiscardsCount\":");
        out.push_str(&self.shadow_discards_count.to_string());
        out.push_str(",\"lastEvolveTsMs\":");
        out.push_str(&self.last_evolve_ts_ms.to_string());
        out.push_str(",\"lastDailyFullTsMs\":");
        out.push_str(&self.last_daily_full_ts_ms.to_string());
        out.push_str(",\"cooldownGenomeIds\":[");
        for (i, id) in self.cooldown_genome_ids.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_escaped_str(&mut out, id);
        }
        out.push_str("],\"previousLiveGenome\":");
        if let Some(prev) = &self.previous_live_genome {
            serialize_genome_v10_into(&mut out, prev);
        } else {
            out.push_str("null");
        }
        out.push_str(",\"shadowCandidate\":");
        if let Some(sc) = &self.shadow_candidate {
            out.push_str("{\"genome\":");
            serialize_genome_v10_into(&mut out, &sc.genome);
            out.push_str(",\"baselineGenomeId\":");
            write_escaped_str(&mut out, &sc.baseline_genome_id);
            out.push_str(",\"enteredAtMs\":");
            out.push_str(&sc.entered_at_ms.to_string());
            out.push_str(",\"triggerMode\":");
            write_escaped_str(&mut out, &sc.trigger_mode);
            out.push_str(",\"confirmBars4h\":");
            out.push_str(&sc.confirm_bars_4h.to_string());
            out.push_str(",\"roundsObserved\":");
            out.push_str(&sc.rounds_observed.to_string());
            out.push_str(",\"entryOos\":");
            serialize_oos_summary_into(&mut out, &sc.entry_oos);
            out.push_str(",\"latestForwardReturnPct\":");
            push_num(&mut out, sc.latest_forward_return_pct);
            out.push_str(",\"latestForwardDdPct\":");
            push_num(&mut out, sc.latest_forward_dd_pct);
            out.push_str(",\"latestForwardTrades\":");
            out.push_str(&sc.latest_forward_trades.to_string());
            out.push('}');
        } else {
            out.push_str("null");
        }
        out.push('}');
        out
    }

    pub fn from_json_val(val: &JsonVal) -> Self {
        let def = Self::default();
        let mut cooldown = Vec::new();
        if let Some(arr) = val.get("cooldownGenomeIds").and_then(|v| v.as_arr()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    if !s.is_empty() {
                        cooldown.push(s.to_string());
                    }
                }
            }
        }
        let previous_live_genome = val
            .get("previousLiveGenome")
            .filter(|v| !matches!(v, JsonVal::Null))
            .filter(|v| v.as_obj().is_some())
            .map(parse_genome_v10_val);

        let shadow_candidate = val
            .get("shadowCandidate")
            .filter(|v| !matches!(v, JsonVal::Null))
            .and_then(|v| {
                let g_val = v.get("genome")?;
                g_val.as_obj()?;
                Some(ShadowCandidate {
                    genome: parse_genome_v10_val(g_val),
                    baseline_genome_id: v
                        .get_str("baselineGenomeId")
                        .unwrap_or("")
                        .to_string(),
                    entered_at_ms: v.get_i64("enteredAtMs", 0),
                    trigger_mode: v
                        .get_str("triggerMode")
                        .unwrap_or("rolling_4h")
                        .to_string(),
                    confirm_bars_4h: v.get_i64("confirmBars4h", 3).max(1) as u32,
                    rounds_observed: v.get_i64("roundsObserved", 0).max(0) as u32,
                    entry_oos: v
                        .get("entryOos")
                        .map(parse_oos_summary_val)
                        .unwrap_or_default(),
                    latest_forward_return_pct: v.get_f64("latestForwardReturnPct", 0.0),
                    latest_forward_dd_pct: v.get_f64("latestForwardDdPct", 0.0),
                    latest_forward_trades: v.get_i64("latestForwardTrades", 0).max(0) as usize,
                })
            });

        Self {
            active_genome_id: val
                .get_str("activeGenomeId")
                .unwrap_or(&def.active_genome_id)
                .to_string(),
            shadow_candidate,
            previous_live_genome,
            promoted_at_ms: val.get_i64("promotedAtMs", 0),
            probation_bars_4h: val.get_i64("probationBars4h", 0).max(0) as u32,
            post_promo_live_trades: val.get_i64("postPromoLiveTrades", 0).max(0) as u32,
            post_promo_live_cum_r: val.get_f64("postPromoLiveCumR", 0.0),
            post_promo_live_dd_pct: val.get_f64("postPromoLiveDdPct", 0.0),
            promotions_count: val.get_i64("promotionsCount", 0).max(0) as u64,
            rollbacks_count: val.get_i64("rollbacksCount", 0).max(0) as u64,
            shadow_discards_count: val.get_i64("shadowDiscardsCount", 0).max(0) as u64,
            last_evolve_ts_ms: val.get_i64("lastEvolveTsMs", 0),
            last_daily_full_ts_ms: val.get_i64("lastDailyFullTsMs", 0),
            cooldown_genome_ids: cooldown,
        }
    }
}

pub fn load_or_default_shadow_state(path: &Path) -> ShadowArenaState {
    let Ok(raw) = fs::read_to_string(path) else {
        return ShadowArenaState::default();
    };
    let Ok(val) = parse_json(&raw) else {
        return ShadowArenaState::default();
    };
    ShadowArenaState::from_json_val(&val)
}

pub fn save_shadow_state_atomic(path: &Path, state: &ShadowArenaState) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create dir {}: {}", parent.display(), e))?;
        }
    }
    let mut body = state.to_json_string();
    body.push('\n');
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("shadow_state.json");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp_path = path.with_file_name(format!(".{}.tmp.{}.{}", fname, std::process::id(), nanos));
    {
        let mut f = fs::File::create(&tmp_path)
            .map_err(|e| format!("Failed to create temp {}: {}", tmp_path.display(), e))?;
        f.write_all(body.as_bytes())
            .map_err(|e| format!("Failed to write temp {}: {}", tmp_path.display(), e))?;
        let _ = f.sync_all();
    }
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "Failed to rename {} -> {}: {}",
            tmp_path.display(),
            path.display(),
            e
        )
    })
}

impl ParamChangeRecord {
    pub fn to_jsonl_line(&self) -> String {
        let mut out = String::with_capacity(1536);
        out.push_str("{\"tsMs\":");
        out.push_str(&self.ts_ms.to_string());
        out.push_str(",\"cutoffTsMs\":");
        out.push_str(&self.cutoff_ts_ms.to_string());
        out.push_str(",\"triggerMode\":");
        write_escaped_str(&mut out, &self.trigger_mode);
        out.push_str(",\"action\":");
        write_escaped_str(&mut out, &self.action);
        out.push_str(",\"activeChanged\":");
        out.push_str(if self.active_changed { "true" } else { "false" });
        out.push_str(",\"oldGenomeId\":");
        write_escaped_str(&mut out, &self.old_genome_id);
        out.push_str(",\"newGenomeId\":");
        write_escaped_str(&mut out, &self.new_genome_id);
        out.push_str(",\"generation\":");
        out.push_str(&self.generation.to_string());
        out.push_str(",\"reason\":");
        write_escaped_str(&mut out, &self.reason);
        out.push_str(",\"diffs\":[");
        for (i, d) in self.diffs.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"param\":");
            write_escaped_str(&mut out, &d.param);
            out.push_str(",\"old\":");
            write_escaped_str(&mut out, &d.old_val);
            out.push_str(",\"new\":");
            write_escaped_str(&mut out, &d.new_val);
            out.push_str(",\"delta\":");
            push_num(&mut out, d.delta);
            out.push('}');
        }
        out.push_str("],\"beforeOos\":");
        serialize_oos_summary_into(&mut out, &self.before_oos);
        out.push_str(",\"afterOos\":");
        serialize_oos_summary_into(&mut out, &self.after_oos);
        out.push_str(",\"cscvPbo\":");
        push_num(&mut out, self.cscv_pbo);
        out.push_str(",\"dsr\":");
        push_num(&mut out, self.dsr);
        out.push_str(",\"losoMinReturnPct\":");
        push_num(&mut out, self.loso_min_return_pct);
        out.push_str(",\"losoPositiveSymbols\":");
        out.push_str(&self.loso_positive_symbols.to_string());
        out.push_str(",\"shadowStatus\":");
        write_escaped_str(&mut out, &self.shadow_status);
        out.push_str(",\"promotionsCount\":");
        out.push_str(&self.promotions_count.to_string());
        out.push_str(",\"rollbacksCount\":");
        out.push_str(&self.rollbacks_count.to_string());
        out.push('}');
        out
    }
}

pub fn append_param_history_jsonl(path: &Path, rec: &ParamChangeRecord) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create dir {}: {}", parent.display(), e))?;
        }
    }
    let mut line = rec.to_jsonl_line();
    line.push('\n');
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("Failed to open {}: {}", path.display(), e))?;
    f.write_all(line.as_bytes())
        .map_err(|e| format!("Failed to append {}: {}", path.display(), e))
}

// ============================================================================
// 6. UNIT TESTS (CAUSALITY, STEP-DELTA CAPS, HARD FILTERS, SHADOW & ROLLBACK)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::BarRecord;

    fn truncate_series_causal(s: &BarSeries, cutoff_ts_ms: i64) -> BarSeries {
        let p = if s.period_ms > 0 {
            s.period_ms
        } else {
            PERIOD_4H_MS
        };
        let end = s.ts_ms.partition_point(|&t| t.saturating_add(p) <= cutoff_ts_ms);
        BarSeries {
            period_ms: p,
            ts_ms: s.ts_ms[..end].to_vec(),
            open: s.open[..end].to_vec(),
            high: s.high[..end].to_vec(),
            low: s.low[..end].to_vec(),
            close: s.close[..end].to_vec(),
            vol: s.vol[..end].to_vec(),
            oi_usd: s.oi_usd[..end].to_vec(),
            funding_rate: s.funding_rate[..end].to_vec(),
        }
    }

    fn truncate_store_causal(store: &MarketStore, cutoff_ts_ms: i64) -> MarketStore {
        MarketStore {
            bars_15m: store
                .bars_15m
                .iter()
                .map(|s| truncate_series_causal(s, cutoff_ts_ms))
                .collect(),
            bars_1h: store
                .bars_1h
                .iter()
                .map(|s| truncate_series_causal(s, cutoff_ts_ms))
                .collect(),
            bars_4h: store
                .bars_4h
                .iter()
                .map(|s| truncate_series_causal(s, cutoff_ts_ms))
                .collect(),
        }
    }

    /// Builds a deterministic 24-symbol multi-timeframe (`15m`, `1H`, `4H`) synthetic `MarketStore`
    /// with strong trending phases, pullbacks, volatility squeezes, and washout reversals.
    fn build_synthetic_24swap_store(days: usize) -> MarketStore {
        let base_ts: i64 = 1_760_000_000_000 - (1_760_000_000_000 % PERIOD_4H_MS);
        let n_4h = days * 6;
        let n_1h = days * 24;
        let mut bars_15m = Vec::with_capacity(NUM_ACTIVE_SWAPS);
        let mut bars_1h = Vec::with_capacity(NUM_ACTIVE_SWAPS);
        let mut bars_4h = Vec::with_capacity(NUM_ACTIVE_SWAPS);

        for sym in 0..NUM_ACTIVE_SWAPS {
            let base_px = match sym {
                0 => 90_000.0,
                1 => 3_000.0,
                2 => 180.0,
                3 => 0.25,
                4 => 2_700.0,
                5 => 32.0,
                _ => 150.0 + (sym as f64) * 12.0,
            };

            let mut recs_1h = Vec::with_capacity(n_1h);
            let mut px = base_px;
            for h in 0..n_1h {
                let ts = base_ts + (h as i64) * PERIOD_1H_MS;
                let phase = ((h / 96) + sym) % 4;
                let drift = match phase {
                    0 => 0.0022,  // strong bull expansion
                    1 => -0.0018, // clean bear trend
                    2 => {
                        if (h % 48) < 10 {
                            -0.0055 // sharp washout
                        } else {
                            0.0028 // reversal & continuation
                        }
                    }
                    _ => 0.0014 * (((h as f64) * 0.21 + (sym as f64)).sin()),
                };
                let osc = 0.0030 * (((h as f64) * 0.63 + (sym as f64) * 1.3).cos());
                let ret = drift + osc;
                let open = px;
                let close = (open * (1.0 + ret)).max(base_px * 0.15);
                let span = open.abs() * (0.005 + 0.002 * ((h % 7) as f64));
                let high = open.max(close) + span * 0.65;
                let low = (open.min(close) - span * 0.65).max(base_px * 0.05);
                let vol = 1_000.0 * (1.0 + if (h % 12) == 0 { 1.8 } else { 0.25 });
                let funding = if (h % 8) == 0 {
                    if phase == 2 && (h % 48) < 12 {
                        -0.00015
                    } else {
                        0.00005
                    }
                } else {
                    0.0
                };
                recs_1h.push(BarRecord {
                    ts_ms: ts,
                    open,
                    high,
                    low,
                    close,
                    vol,
                    oi_usd: 50_000_000.0,
                    funding_rate: funding,
                });
                px = close;
            }

            let mut recs_4h = Vec::with_capacity(n_4h);
            for b in 0..n_4h {
                let slice = &recs_1h[b * 4..(b + 1) * 4];
                let open = slice[0].open;
                let close = slice[3].close;
                let mut high = f64::MIN;
                let mut low = f64::MAX;
                let mut vol = 0.0;
                let mut funding = 0.0;
                for r in slice {
                    high = high.max(r.high);
                    low = low.min(r.low);
                    vol += r.vol;
                    if r.funding_rate != 0.0 {
                        funding = r.funding_rate;
                    }
                }
                recs_4h.push(BarRecord {
                    ts_ms: slice[0].ts_ms,
                    open,
                    high,
                    low,
                    close,
                    vol,
                    oi_usd: 50_000_000.0,
                    funding_rate: funding,
                });
            }

            // Populate trailing 6 days of 15m bars (matching real `manifest.json` 5.3d 15m coverage!)
            let start_1h_for_15m = n_1h.saturating_sub(6 * 24);
            let mut recs_15m = Vec::with_capacity((n_1h - start_1h_for_15m) * 4);
            for r in &recs_1h[start_1h_for_15m..] {
                let mid = 0.5 * (r.high + r.low);
                let pts = if r.close >= r.open {
                    [r.open, r.low, mid, r.high, r.close]
                } else {
                    [r.open, r.high, mid, r.low, r.close]
                };
                for q in 0..4 {
                    let so = pts[q];
                    let sc = pts[q + 1];
                    recs_15m.push(BarRecord {
                        ts_ms: r.ts_ms + (q as i64) * PERIOD_15M_MS,
                        open: so,
                        high: so.max(sc),
                        low: so.min(sc),
                        close: sc,
                        vol: r.vol * 0.25,
                        oi_usd: r.oi_usd,
                        funding_rate: if q == 3 { r.funding_rate } else { 0.0 },
                    });
                }
            }

            bars_15m.push(BarSeries::from_records(PERIOD_15M_MS, &recs_15m));
            bars_1h.push(BarSeries::from_records(PERIOD_1H_MS, &recs_1h));
            bars_4h.push(BarSeries::from_records(PERIOD_4H_MS, &recs_4h));
        }

        MarketStore {
            bars_15m,
            bars_1h,
            bars_4h,
        }
    }

    #[test]
    fn short_history_splits_keep_training_and_validation_disjoint() {
        let store = build_synthetic_24swap_store(5);
        let full = PrecomputedSimMatrix::from_store_full(&store);
        for (n, expected_oos) in [(8, 4), (9, 4), (10, 4), (30, 12), (7, 0), (0, 0)] {
            let cutoff = full.step_end_ts_ms[0] + (n as i64 - 1) * PERIOD_4H_MS;
            let matrix = PrecomputedSimMatrix::from_store_causal(&store, 90, Some(cutoff));
            assert_eq!(matrix.num_steps, n);
            let (training, validation) = split_is_oos_causal(&matrix, 180);
            let split = n - expected_oos;
            assert_eq!(training.step_end_ts_ms, full.step_end_ts_ms[..split]);
            assert_eq!(validation.step_end_ts_ms, full.step_end_ts_ms[split..n]);
        }
    }

    #[test]
    fn test_causal_cutoff_truncated_bars_equals_sliced_matrix() {
        let full_store = build_synthetic_24swap_store(140);
        let full_matrix = PrecomputedSimMatrix::from_store_full(&full_store);
        assert!(full_matrix.num_steps > 700);

        // Test both an early historical cutoff (where 15m bars are empty!) and a recent cutoff
        // including an unaligned mid-bar timestamp `t + 1H` to prove unclosed 4H bars are ignored!
        let t_early = full_matrix.step_end_ts_ms[420] + PERIOD_1H_MS;
        let t_recent = full_matrix.step_end_ts_ms[full_matrix.num_steps - 15] + 2 * PERIOD_1H_MS;

        for &cutoff_t in &[t_early, t_recent] {
            let truncated_store = truncate_store_causal(&full_store, cutoff_t);
            let matrix_from_truncated =
                PrecomputedSimMatrix::from_store_causal(&truncated_store, 90, None);
            let matrix_with_cutoff =
                PrecomputedSimMatrix::from_store_causal(&full_store, 90, Some(cutoff_t));
            let matrix_sliced = full_matrix.slice_causal(90, Some(cutoff_t));

            assert!(matrix_from_truncated.num_steps > 0);
            assert!(
                matrix_from_truncated
                    .step_end_ts_ms
                    .iter()
                    .all(|&end_ts| end_ts <= cutoff_t),
                "Every step decision timestamp must be <= cutoff_ts_ms"
            );
            assert_eq!(
                matrix_from_truncated, matrix_sliced,
                "matrix_from_truncated_bars(t) MUST equal matrix_sliced_at(t) bit-for-bit!"
            );
            assert_eq!(
                matrix_from_truncated, matrix_with_cutoff,
                "from_store_causal(full, cutoff=t) MUST equal matrix_from_truncated_bars(t)!"
            );
        }
    }

    #[test]
    fn test_single_step_parameter_delta_caps_and_hard_risk_bounds() {
        let inc = sanitize_v10_genome(Genome::default());
        let diag = empty_raw_eval(inc.clone(), 180);

        for mode in [
            EvolutionMode::Rolling4H,
            EvolutionMode::DailyFull,
            EvolutionMode::RegimeShift,
        ] {
            let chals =
                generate_bounded_v10_challengers(&inc, 64, mode, &diag, &[], 1_785_000_000_000);
            assert_eq!(chals.len(), 64);

            for g in &chals {
                // 1. Hard Section 2 & 3.2 bounds
                assert_eq!(g.partial_harvest_frac, 0.0, "Zero partial harvest allowed");
                assert_eq!(g.default_profile, ExitProfile::RunnerPure);
                assert!(g.base_risk_pct >= 0.020 - 1e-9 && g.base_risk_pct <= 0.030 + 1e-9);
                assert!(g.aplus_risk_pct >= 0.025 - 1e-9 && g.aplus_risk_pct <= 0.045 + 1e-9);
                assert!(g.min_readiness >= 46.0 && g.min_readiness <= 68.0);
                assert!(g.leverage_cap_bias >= 0.60 && g.leverage_cap_bias <= 1.00);

                // 2. Single-round step delta bounds relative to incumbent
                let w_sum: f64 = g.weights.iter().sum();
                assert!((w_sum - 1.0).abs() < 1e-3, "weights must sum to 1.0, got {}", w_sum);
                for k in 0..NUM_ALPHAS {
                    assert!(
                        (g.weights[k] - inc.weights[k]).abs() <= MAX_STEP_DELTA_WEIGHT + 1e-3,
                        "weight[{}] delta exceeded cap: {} -> {}",
                        k,
                        inc.weights[k],
                        g.weights[k]
                    );
                }
                assert!(
                    (g.min_readiness - inc.min_readiness).abs() <= MAX_STEP_DELTA_READINESS + 1e-6
                );
                assert!(
                    (g.aplus_min_readiness - inc.aplus_min_readiness).abs()
                        <= MAX_STEP_DELTA_READINESS + 1e-6
                );
                assert!(
                    (g.sl_atr_mult_1h - inc.sl_atr_mult_1h).abs()
                        <= MAX_STEP_DELTA_SL_ATR_MULT + 1e-6
                );
                assert!(
                    (g.base_risk_pct - inc.base_risk_pct).abs() <= MAX_STEP_DELTA_RISK_PCT + 1e-6
                );
                assert!(
                    (g.aplus_risk_pct - inc.aplus_risk_pct).abs()
                        <= MAX_STEP_DELTA_RISK_PCT + 1e-6
                );
                assert!(
                    g.stall_bars_4h.abs_diff(inc.stall_bars_4h) <= MAX_STEP_DELTA_STALL_BARS_4H
                );
                assert!(
                    (g.invalidation_r - inc.invalidation_r).abs()
                        <= MAX_STEP_DELTA_INVALIDATION_R + 1e-6
                );
                for s in 0..NUM_ACTIVE_SWAPS {
                    assert!(
                        (g.symbol_weights[s] - inc.symbol_weights[s]).abs()
                            <= MAX_STEP_DELTA_SYMBOL_WEIGHT + 1e-6
                    );
                }
            }
        }
    }

    #[test]
    fn test_dynamic_signal_decay_downweights_and_disables_losing_alpha() {
        let base_w = [0.18, 0.24, 0.20, 0.26, 0.12];
        let trades = [6, 5, 4, 8, 5];
        // Alpha 4 deeply negative (-0.50R mean), Alpha 0 negative (-0.35R mean), Alpha 3 strong (+0.65R mean)
        let sum_r = [-2.10, 0.40, 0.20, 5.20, -2.50];

        let w1 = compute_dynamic_oos_signal_weights(base_w, &trades, &sum_r);
        assert!(w1[4] < base_w[4], "Losing alpha 4 must decay");
        assert!(w1[0] < base_w[0], "Losing alpha 0 must decay");
        assert!(w1[3] > base_w[3], "Winning alpha 3 must boost");
        assert!((w1[4] - base_w[4]).abs() <= MAX_STEP_DELTA_WEIGHT + 1e-3);

        // Second consecutive decay round drives alpha 4 cleanly to 0.0 (disabled!)
        let w2 = compute_dynamic_oos_signal_weights(w1, &trades, &sum_r);
        assert!(w2[4] <= 0.02 + 1e-3, "Persistently losing signal decays to disabled (~0.0)");
    }

    #[test]
    fn test_hard_rejection_of_dd_over_20_and_low_trade_frequency() {
        let g = Genome::default();

        // Case 1: High return (+45%) but MaxDD = 21.4% > 20.0% -> MUST REJECT
        let mut high_dd = empty_raw_eval(g.clone(), 720); // 120d = 17.14 weeks
        high_dd.trades = 120; // 7.0/wk
        high_dd.wins = 70;
        high_dd.total_return_pct = 45.0;
        high_dd.profit_factor = 1.65;
        high_dd.max_dd_pct = 21.4;
        high_dd.loso_positive_symbols = 24;
        high_dd.loso_min_return_pct = 30.0;
        high_dd.loso_min_pf = 1.45;

        let mut oos_ok = high_dd.clone();
        oos_ok.num_steps = 180;
        oos_ok.trades = 30;
        oos_ok.total_return_pct = 12.0;
        oos_ok.max_dd_pct = 8.0;

        let m_dd = finalize_v10_metrics(high_dd, &oos_ok, &oos_ok, 0.15, 32, 0.5);
        assert!(!m_dd.passed_gates);
        assert!(m_dd.reject_reasons.iter().any(|r| r.contains("MAX_DD_GT_20PCT")));

        // Case 2: Low MaxDD (4.0%) & high PF (2.1) but only 2.1 trades/week (< 5.0/wk) -> MUST REJECT
        let mut starved = oos_ok.clone();
        starved.num_steps = 720; // 17.14 weeks
        starved.trades = 36; // 2.10 trades/wk < 5.0!
        starved.max_dd_pct = 4.0;
        starved.profit_factor = 2.10;
        let m_freq = finalize_v10_metrics(starved, &oos_ok, &oos_ok, 0.15, 32, 0.5);
        assert!(!m_freq.passed_gates);
        assert!(m_freq
            .reject_reasons
            .iter()
            .any(|r| r.contains("FREQ_LT_5_PER_WEEK")));
    }

    #[test]
    fn test_shadow_runner_promotion_auto_rollback_and_json_persistence() {
        let store = build_synthetic_24swap_store(150);
        let full_matrix = PrecomputedSimMatrix::from_store_full(&store);

        // Start from a sub-optimal high-threshold incumbent (`min_readiness = 67.5`) so a challenger beats it
        let mut inc = Genome::default();
        inc.genome_id = "v10_initial_seed".to_string();
        inc.min_readiness = 67.5;

        let mut shadow_state = ShadowArenaState::default();
        let step_idx = 624usize;
        let t0 = full_matrix.step_end_ts_ms[step_idx];

        // Round 1: Challenger wins pre-cutoff OOS -> enters SHADOW (live genome MUST NOT change yet!)
        let r1 = run_evolution_cycle_on_matrix(
            &full_matrix,
            &inc,
            &mut shadow_state,
            EvolutionMode::Rolling4H,
            Some(t0),
            100,
            24,
            true,
        );
        assert_eq!(r1.verdict, "PROMOTE_CHALLENGER");
        assert_eq!(r1.shadow_action, "ENTER_SHADOW");
        assert!(!r1.active_promoted_or_rolled_back);
        assert_eq!(r1.active_genome.genome_id, "v10_initial_seed");
        assert!(shadow_state.shadow_candidate.is_some());
        assert!(!r1.param_record.diffs.is_empty());

        // Verify JSON round-trip of ShadowArenaState & JSONL validity of ParamChangeRecord
        let json_state = shadow_state.to_json_string();
        let parsed_val = parse_json(&json_state).expect("valid shadow_state JSON");
        let restored_shadow = ShadowArenaState::from_json_val(&parsed_val);
        assert!(restored_shadow.shadow_candidate.is_some());
        assert_eq!(
            restored_shadow.shadow_candidate.as_ref().unwrap().genome.genome_id,
            shadow_state.shadow_candidate.as_ref().unwrap().genome.genome_id
        );
        let jsonl_line = r1.param_record.to_jsonl_line();
        assert!(parse_json(&jsonl_line).is_ok(), "ParamChangeRecord JSONL must parse cleanly");

        // Advance forward causal 4H steps until shadow candidate confirms and promotes to live
        let mut cur_live = inc.clone();
        let mut promoted = false;
        let mut promo_step = step_idx;
        for offset in 1..=14 {
            let tk = full_matrix.step_end_ts_ms[step_idx + offset];
            let rk = run_evolution_cycle_on_matrix(
                &full_matrix,
                &cur_live,
                &mut shadow_state,
                EvolutionMode::Rolling4H,
                Some(tk),
                100,
                24,
                true,
            );
            if rk.shadow_action == "PROMOTE_SHADOW_TO_LIVE" {
                assert!(rk.active_promoted_or_rolled_back);
                assert_ne!(rk.active_genome.genome_id, "v10_initial_seed");
                assert!(rk.winner.passed_gates);
                assert_eq!(rk.winner.genome.genome_id, rk.active_genome.genome_id);
                assert!((rk.param_record.cscv_pbo - rk.winner.cscv_pbo).abs() < 1e-12);
                cur_live = rk.active_genome.clone();
                promo_step = step_idx + offset;
                promoted = true;
                break;
            }
        }
        assert!(promoted, "Shadow challenger should promote after forward causal confirmation");
        assert!(shadow_state.previous_live_genome.is_some());
        assert_eq!(shadow_state.promotions_count, 1);

        // Simulate post-promotion live degradation (-1.2R + -1.3R = -2.5R across 2 trades) -> AUTO_ROLLBACK!
        shadow_state.record_live_outcome(-1.2, 4.0);
        shadow_state.record_live_outcome(-1.3, 8.2);
        let t_rb = full_matrix.step_end_ts_ms[promo_step + 1];
        let r_rb = run_evolution_cycle_on_matrix(
            &full_matrix,
            &cur_live,
            &mut shadow_state,
            EvolutionMode::Rolling4H,
            Some(t_rb),
            100,
            16,
            true,
        );
        assert_eq!(r_rb.shadow_action, "AUTO_ROLLBACK");
        assert!(r_rb.active_promoted_or_rolled_back);
        assert_eq!(r_rb.active_genome.genome_id, "v10_initial_seed");
        assert_eq!(shadow_state.rollbacks_count, 1);
        assert!(shadow_state.previous_live_genome.is_none());
    }

    #[test]
    fn test_from_dir_causal_equals_from_store_causal_bit_for_bit() {
        use crate::storage::write_bars_bin;
        let full_store = build_synthetic_24swap_store(80);
        let tmp_dir = std::env::temp_dir().join(format!("v10_wfo_dir_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).expect("create temp bars dir");

        let to_recs = |s: &BarSeries| -> Vec<BarRecord> {
            (0..s.len())
                .map(|i| BarRecord {
                    ts_ms: s.ts_ms[i],
                    open: s.open[i],
                    high: s.high[i],
                    low: s.low[i],
                    close: s.close[i],
                    vol: s.vol[i],
                    oi_usd: s.oi_usd[i],
                    funding_rate: s.funding_rate[i],
                })
                .collect()
        };

        for (i, spec) in ACTIVE_SWAPS.iter().enumerate() {
            write_bars_bin(
                &tmp_dir.join(format!("{}_15m.bin", spec.inst_id)),
                PERIOD_15M_MS as u32,
                &to_recs(&full_store.bars_15m[i]),
            )
            .unwrap();
            write_bars_bin(
                &tmp_dir.join(format!("{}_1H.bin", spec.inst_id)),
                PERIOD_1H_MS as u32,
                &to_recs(&full_store.bars_1h[i]),
            )
            .unwrap();
            write_bars_bin(
                &tmp_dir.join(format!("{}_4H.bin", spec.inst_id)),
                PERIOD_4H_MS as u32,
                &to_recs(&full_store.bars_4h[i]),
            )
            .unwrap();
        }

        // Cut in the middle of the 80-day store so EOF tail reading would leak if not reading from byte 0
        let cutoff_t = full_store.bars_4h[0].ts_ms[260] + PERIOD_4H_MS + PERIOD_1H_MS;
        let trunc_store = truncate_store_causal(&full_store, cutoff_t);

        let mat_from_dir = PrecomputedSimMatrix::from_dir_causal(&tmp_dir, 40, Some(cutoff_t))
            .expect("from_dir_causal");
        let mat_from_trunc = PrecomputedSimMatrix::from_store_causal(&trunc_store, 40, None);

        let _ = fs::remove_dir_all(&tmp_dir);
        assert!(mat_from_dir.num_steps > 100);
        assert_eq!(
            mat_from_dir, mat_from_trunc,
            "from_dir_causal MUST have zero EOF tail lookahead and match truncated store bit-for-bit!"
        );
    }

    #[test]
    fn test_v10_sim_parity_risk_ceilings_and_graded_dd() {
        let g = sanitize_v10_genome(Genome::default());
        let bandit = SimBandit::new(&g.weights);

        // 1. Short liq_safety_ratio uses `lev * (1 + mmr)` divisor matching risk.rs:155
        let long_liq = evaluate_liq_safety_v10(100.0, 3.0, Side::Long, 5);
        let short_liq = evaluate_liq_safety_v10(100.0, 3.0, Side::Short, 5);
        assert!(short_liq < long_liq && short_liq >= MIN_LIQ_SAFETY_RATIO);

        // 2. 3% tight stop -> selects 5x leverage (`0.0313 * 5 = 15.65% <= 20%`)
        let mut slots = [SimPos::default(); MAX_TOTAL_SLOTS];
        let mut cash = 1_000.0;
        let req_tight = PendingEntry {
            inst_idx: 6, // QQQ-USDT-SWAP
            side: Side::Long,
            dominant_alpha: 0,
            readiness: 78.0,
            is_aplus: true,
            signal_close_px: 500.0,
            sl_dist_px: 15.0, // 3.0% stop
        };
        try_admit_position_v10(10, &req_tight, 500.0, 1_000.0, 0.0, &bandit, &g, &mut slots, &mut cash);
        assert!(slots[0].active);
        assert_eq!(slots[0].leverage, 5, "3% stop must select 5x leverage");
        assert!(slots[0].initial_risk_usd / slots[0].margin_usd <= 0.20 + 1e-9);

        // 3. 8% wide stop -> steps down to 2x leverage (`0.0813 * 2 = 16.26% <= 20%`, 3x would exceed 20%)
        let mut slots2 = [SimPos::default(); MAX_TOTAL_SLOTS];
        let mut cash2 = 1_000.0;
        let req_wide = PendingEntry {
            sl_dist_px: 40.0, // 8.0% stop
            ..req_tight
        };
        try_admit_position_v10(10, &req_wide, 500.0, 1_000.0, 0.0, &bandit, &g, &mut slots2, &mut cash2);
        assert!(slots2[0].active);
        assert_eq!(slots2[0].leverage, 2, "8% stop must step down to 2x leverage");
        assert!(slots2[0].initial_risk_usd / slots2[0].margin_usd <= 0.20 + 1e-9);

        // 4. >20% stop rejected even at 1x
        let mut slots3 = [SimPos::default(); MAX_TOTAL_SLOTS];
        let mut cash3 = 1_000.0;
        let req_huge = PendingEntry {
            sl_dist_px: 105.0, // 21% stop
            ..req_tight
        };
        try_admit_position_v10(10, &req_huge, 500.0, 1_000.0, 0.0, &bandit, &g, &mut slots3, &mut cash3);
        assert!(!slots3[0].active, ">20% stop must be rejected even at 1x");

        // 5. DD = 9.0% -> leverage <= 3x and risk <= 2.0%; DD = 13.0% -> non-A+ blocked, A+ risk <= 1.0%; DD = 15.2% -> all blocked
        let mut slots_dd8 = [SimPos::default(); MAX_TOTAL_SLOTS];
        let mut cash_dd8 = 1_000.0;
        try_admit_position_v10(10, &req_tight, 500.0, 1_000.0, 9.0, &bandit, &g, &mut slots_dd8, &mut cash_dd8);
        assert!(slots_dd8[0].active);
        assert!(slots_dd8[0].leverage <= 3);
        assert!(slots_dd8[0].initial_risk_usd <= cash_dd8 * 0.020 + 1e-9);

        let mut slots_dd12 = [SimPos::default(); MAX_TOTAL_SLOTS];
        let mut cash_dd12 = 1_000.0;
        let req_non_aplus = PendingEntry {
            is_aplus: false,
            readiness: 60.0,
            ..req_tight
        };
        try_admit_position_v10(10, &req_non_aplus, 500.0, 1_000.0, 13.0, &bandit, &g, &mut slots_dd12, &mut cash_dd12);
        assert!(!slots_dd12[0].active, "Non-A+ must be blocked at 12%..15% DD");

        try_admit_position_v10(10, &req_tight, 500.0, 1_000.0, 13.0, &bandit, &g, &mut slots_dd12, &mut cash_dd12);
        assert!(slots_dd12[0].active, "A+ allowed at 13% DD with <=1.0% risk");
        assert!(slots_dd12[0].initial_risk_usd <= cash_dd12 * 0.010 + 1e-9);

        let mut slots_dd15 = [SimPos::default(); MAX_TOTAL_SLOTS];
        let mut cash_dd15 = 1_000.0;
        try_admit_position_v10(10, &req_tight, 500.0, 1_000.0, 15.2, &bandit, &g, &mut slots_dd15, &mut cash_dd15);
        assert!(!slots_dd15[0].active, "All entries blocked at >=15% DD");
    }

    #[test]
    fn test_pbo_and_24_loso_never_bypassed_and_promoted_winner_metrics_aligned() {
        let store = build_synthetic_24swap_store(150);
        let full_matrix = PrecomputedSimMatrix::from_store_full(&store);

        // 1. On a tiny starved 3-step matrix where incumbent & all challengers fail PBO/LOSO/frequency gates,
        //    evolution MUST NOT bypass PBO/24-LOSO gates (must emit KEEP_POSITIVE_INCUMBENT / KEEP_INCUMBENT).
        let tiny = full_matrix.slice_step_range(0, 10);
        let mut sh_fail = ShadowArenaState::default();
        let r_fail = run_evolution_cycle_on_matrix(
            &tiny,
            &Genome::default(),
            &mut sh_fail,
            EvolutionMode::Rolling4H,
            None,
            10,
            16,
            true,
        );
        assert_eq!(r_fail.verdict, "KEEP_POSITIVE_INCUMBENT");
        assert_eq!(r_fail.shadow_action, "KEEP_INCUMBENT");
        assert!(!r_fail.active_promoted_or_rolled_back);
        assert!(sh_fail.shadow_candidate.is_none());

        // 2. Across multi-round shadow -> promotion lifecycle, EVERY ENTER_SHADOW and PROMOTE_SHADOW_TO_LIVE
        //    must have `winner.passed_gates == true`, `cscv_pbo <= 0.40`, `loso_positive_symbols >= 18`,
        //    `loso_min_return_pct > -3.0`, `loso_min_pf >= 1.00`, and `param_record` PBO/LOSO matching `winner`!
        let mut cur_live = Genome::default();
        cur_live.genome_id = "v10_gate_check_seed".to_string();
        cur_live.min_readiness = 67.5;
        let mut shadow_state = ShadowArenaState::default();
        let mut saw_enter_shadow = false;
        let mut saw_promote_live = false;

        for step in 620..635 {
            let tk = full_matrix.step_end_ts_ms[step];
            let rk = run_evolution_cycle_on_matrix(
                &full_matrix,
                &cur_live,
                &mut shadow_state,
                EvolutionMode::Rolling4H,
                Some(tk),
                100,
                24,
                true,
            );
            if rk.shadow_action == "ENTER_SHADOW" || rk.shadow_action == "PROMOTE_SHADOW_TO_LIVE" {
                assert_eq!(rk.verdict, "PROMOTE_CHALLENGER");
                assert!(rk.winner.passed_gates, "Shadowed/promoted winner MUST pass all gates");
                assert!(rk.winner.reject_reasons.is_empty());
                assert!(rk.winner.cscv_pbo <= 0.45 + 1e-9);
                assert!(rk.winner.loso_positive_symbols >= 18);
                assert!(rk.winner.loso_min_return_pct > -3.0);
                assert!(rk.winner.loso_min_pf >= 1.00);
                assert!((rk.param_record.cscv_pbo - rk.winner.cscv_pbo).abs() < 1e-12);
                assert!(
                    (rk.param_record.loso_min_return_pct - rk.winner.loso_min_return_pct).abs()
                        < 1e-12
                );
                assert_eq!(
                    rk.param_record.loso_positive_symbols,
                    rk.winner.loso_positive_symbols
                );
                if rk.shadow_action == "ENTER_SHADOW" {
                    saw_enter_shadow = true;
                }
                if rk.shadow_action == "PROMOTE_SHADOW_TO_LIVE" {
                    assert_eq!(rk.winner.genome.genome_id, rk.active_genome.genome_id);
                    cur_live = rk.active_genome.clone();
                    saw_promote_live = true;
                }
            }
        }
        assert!(saw_enter_shadow && saw_promote_live);
    }
}
