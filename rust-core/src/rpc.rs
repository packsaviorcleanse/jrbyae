// 📡 Signals → https://194-242-56-10.sslip.io/m/gh
//! Zero-dependency JSON-RPC engine, V10 state persistence, and persistent `< 250us` Unix Domain Socket server.
//! JSON field names match `go-gateway/pkg/contracts/types.go` byte-for-byte.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::alphas::compute_all_alphas;
use crate::exits::evaluate_exits_with_account;
use crate::json::{parse_json, write_escaped_str, JsonVal};
use crate::regime::{
    detect_regime_and_session, rank_entry_candidates_at, update_bandit_and_cusum,
};
use crate::risk::{
    compute_portfolio_risk, solve_entry_sizing, validate_risk_reducing_action,
};
use crate::sha256::verify_immutable_floors;
use crate::storage::{load_market_store_tail, MarketStore};
use crate::types::{
    find_instrument, AccountState, AssetFlowIntel, BanditCusumState, BarSeries, ClusterId,
    EntryCandidate, ExitAction, ExitProfile, Genome, IntelSnapshot, LiveQuote, OpenPosition, Side,
    SizingPlan, ACTIVE_SWAPS, ALPHA_NAMES, MAX_STANDARD_LEVERAGE, NUM_ACTIVE_SWAPS, NUM_ALPHAS,
    PERP_DEFAULT_RISK_PCT,
};
use crate::wfo::{
    append_param_history_jsonl, load_or_default_shadow_state, parse_genome_v10_val,
    run_evolution_cycle, run_evolution_cycle_on_matrix, save_shadow_state_atomic,
    serialize_genome_v10_into, EvolutionMode, PrecomputedSimMatrix, ShadowArenaState, WfoMetrics,
    WfoTournamentResult,
};

#[derive(Debug, Clone)]
pub struct RpcConfig {
    pub bars_dir: PathBuf,
    pub active_genome_path: PathBuf,
    pub bandit_state_path: PathBuf,
    pub evolution_report_path: PathBuf,
    pub shadow_state_path: PathBuf,
    pub param_history_path: PathBuf,
    pub last_scan_path: PathBuf,
    pub floors_path: PathBuf,
    pub governance_path: Option<PathBuf>,
}

impl RpcConfig {
    pub fn new(
        bars_dir: PathBuf,
        state_dir: PathBuf,
        floors_path: PathBuf,
        governance_path: Option<PathBuf>,
    ) -> Self {
        Self {
            bars_dir,
            active_genome_path: state_dir.join("active_genome.json"),
            bandit_state_path: state_dir.join("bandit_state.json"),
            evolution_report_path: state_dir.join("evolution_latest.json"),
            shadow_state_path: state_dir.join("shadow_state.json"),
            param_history_path: state_dir.join("param_history.jsonl"),
            last_scan_path: state_dir.join("last_scan.json"),
            floors_path,
            governance_path,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OrderCheckPayload {
    pub action: String,
    pub inst_id: String,
    pub side: String,
    pub limit_px: f64,
    pub sl_px: f64,
    pub tp_px: Option<f64>,
    pub target_margin_usd: Option<f64>,
    pub risk_pct: f64,
    pub max_lever: u32,
    pub close_fraction: Option<f64>,
    pub profile: Option<String>,
    pub is_aplus: bool,
}

#[derive(Debug, Clone)]
pub struct OutcomePayload {
    pub alpha_idx: usize,
    pub side_is_short: bool,
    pub realized_r: f64,
}

#[derive(Debug, Clone)]
pub struct KernelScanRequest {
    pub cmd: String,
    pub now_ms: i64,
    pub cutoff_ts_ms: Option<i64>,
    pub mode: String,
    pub allow_extended_hours_us: bool,
    pub target_margin_usd: f64,
    pub default_risk_pct: f64,
    pub account: AccountState,
    pub positions: Vec<OpenPosition>,
    pub quotes: [Option<LiveQuote>; NUM_ACTIVE_SWAPS],
    pub intel: IntelSnapshot,
    pub order: Option<OrderCheckPayload>,
    pub outcome: Option<OutcomePayload>,
    pub challengers: usize,
    pub days: usize,
    pub promote: bool,
    pub floors_path_override: Option<PathBuf>,
    pub governance_path_override: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct KernelScanResponse {
    pub ok: bool,
    pub error: String,
    pub elapsed_us: i64,
    pub floors_ok: bool,
    pub floors_sha256: String,
    pub active_genome_id: String,
    pub active_generation: u64,
    pub global_regime: String,
    pub cluster_regimes: [(ClusterId, String); 6],
    pub session_us: String,
    pub open_risk_pct: f64,
    pub crypto_beta_long_pct: f64,
    pub crypto_beta_short_pct: f64,
    pub short_drift_alert: bool,
    pub effective_weights: [f64; NUM_ALPHAS],
    pub exit_actions: Vec<ExitAction>,
    pub candidates: Vec<EntryCandidate>,
    pub order_plan: Option<SizingPlan>,
}

impl KernelScanResponse {
    pub fn empty_error(err: String, elapsed_us: i64, floors_ok: bool, floors_sha256: String) -> Self {
        Self {
            ok: false,
            error: err,
            elapsed_us,
            floors_ok,
            floors_sha256,
            active_genome_id: String::new(),
            active_generation: 0,
            global_regime: "UNKNOWN".to_string(),
            cluster_regimes: default_cluster_regimes(),
            session_us: "UNKNOWN".to_string(),
            open_risk_pct: 0.0,
            crypto_beta_long_pct: 0.0,
            crypto_beta_short_pct: 0.0,
            short_drift_alert: false,
            effective_weights: BanditCusumState::default().effective_weights,
            exit_actions: Vec::new(),
            candidates: Vec::new(),
            order_plan: None,
        }
    }
}

fn default_cluster_regimes() -> [(ClusterId, String); 6] {
    [
        (ClusterId::CryptoMajor, "CHOP_MEAN_REVERT".to_string()),
        (ClusterId::CryptoEquity, "CHOP_MEAN_REVERT".to_string()),
        (ClusterId::AiSemi, "CHOP_MEAN_REVERT".to_string()),
        (ClusterId::MegaTech, "CHOP_MEAN_REVERT".to_string()),
        (ClusterId::UsIndex, "CHOP_MEAN_REVERT".to_string()),
        (ClusterId::Metals, "CHOP_MEAN_REVERT".to_string()),
    ]
}

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn empty_market_store() -> MarketStore {
    let build = |period_ms: i64| -> Vec<BarSeries> {
        (0..NUM_ACTIVE_SWAPS)
            .map(|_| BarSeries {
                period_ms,
                ..BarSeries::default()
            })
            .collect()
    };
    MarketStore {
        bars_15m: build(900_000),
        bars_1h: build(3_600_000),
        bars_4h: build(14_400_000),
    }
}

/// Loads full multi-timeframe binary bar store across all 24 active swaps (`0, 0, 0` = full history,
/// ~10.26 MB total in `< 4.5 ms`) so both live runtime and 180-day causal `cutoff_ts_ms` replays
/// slice causally in memory with zero tail-starvation and zero EOF lookahead.
pub fn load_store_or_empty(bars_dir: &Path) -> MarketStore {
    match load_market_store_tail(bars_dir, 0, 0, 0) {
        Ok(mut store) => {
            while store.bars_15m.len() < NUM_ACTIVE_SWAPS {
                store.bars_15m.push(BarSeries {
                    period_ms: 900_000,
                    ..BarSeries::default()
                });
            }
            while store.bars_1h.len() < NUM_ACTIVE_SWAPS {
                store.bars_1h.push(BarSeries {
                    period_ms: 3_600_000,
                    ..BarSeries::default()
                });
            }
            while store.bars_4h.len() < NUM_ACTIVE_SWAPS {
                store.bars_4h.push(BarSeries {
                    period_ms: 14_400_000,
                    ..BarSeries::default()
                });
            }
            store
        }
        Err(_) => empty_market_store(),
    }
}

pub fn write_text_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create dir {}: {}", parent.display(), e))?;
        }
    }
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("v9_state.json");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp_path = path.with_file_name(format!(".{}.tmp.{}.{}", fname, std::process::id(), nanos));
    {
        let mut f = fs::File::create(&tmp_path)
            .map_err(|e| format!("Failed to create temp {}: {}", tmp_path.display(), e))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("Failed to write temp {}: {}", tmp_path.display(), e))?;
        let _ = f.sync_all();
    }
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("Failed to rename {} -> {}: {}", tmp_path.display(), path.display(), e)
    })
}

// ---------------- Genome & Bandit Persistence ----------------

pub fn load_or_default_genome(path: &Path) -> Genome {
    let Ok(raw) = fs::read_to_string(path) else {
        return Genome::default();
    };
    let Ok(val) = parse_json(&raw) else {
        return Genome::default();
    };
    parse_genome_val(&val)
}

pub fn parse_genome_val(val: &JsonVal) -> Genome {
    parse_genome_v10_val(val)
}

pub fn serialize_genome_into(out: &mut String, g: &Genome) {
    serialize_genome_v10_into(out, g);
}

pub fn save_genome_atomic(path: &Path, g: &Genome) -> Result<(), String> {
    let mut out = String::with_capacity(1024);
    serialize_genome_into(&mut out, g);
    out.push('\n');
    write_text_atomic(path, &out)
}

pub fn load_or_default_bandit(path: &Path) -> BanditCusumState {
    let Ok(raw) = fs::read_to_string(path) else {
        return BanditCusumState::default();
    };
    let Ok(val) = parse_json(&raw) else {
        return BanditCusumState::default();
    };
    let def = BanditCusumState::default();
    let mut alpha_ewma_r = def.alpha_ewma_r;
    if let Some(arr) = val.get("alphaEwmaR").and_then(|v| v.as_arr()) {
        for i in 0..arr.len().min(NUM_ALPHAS) {
            alpha_ewma_r[i] = arr[i].as_f64().unwrap_or(0.0);
        }
    }
    let mut alpha_counts = def.alpha_counts;
    if let Some(arr) = val.get("alphaCounts").and_then(|v| v.as_arr()) {
        for i in 0..arr.len().min(NUM_ALPHAS) {
            alpha_counts[i] = arr[i].as_i64().unwrap_or(0).max(0) as u32;
        }
    }
    let mut effective_weights = def.effective_weights;
    if let Some(ew) = val.get("effectiveWeights") {
        if let Some(arr) = ew.as_arr() {
            if arr.len() == NUM_ALPHAS {
                for i in 0..NUM_ALPHAS {
                    effective_weights[i] =
                        arr[i].as_f64().unwrap_or(def.effective_weights[i]).max(0.0);
                }
            }
        } else if let Some(obj) = ew.as_obj() {
            for (i, name) in ALPHA_NAMES.iter().enumerate() {
                if let Some(x) = obj.get(*name).and_then(|v| v.as_f64()) {
                    effective_weights[i] = x.max(0.0);
                }
            }
        }
    }
    let sum_ew: f64 = effective_weights.iter().sum();
    if sum_ew > 1e-9 {
        for w in &mut effective_weights {
            *w /= sum_ew;
        }
    } else {
        effective_weights = def.effective_weights;
    }

    BanditCusumState {
        alpha_ewma_r,
        alpha_counts,
        effective_weights,
        long_cusum_neg: val.get_f64("longCusumNeg", 0.0).max(0.0),
        short_cusum_neg: val.get_f64("shortCusumNeg", 0.0).max(0.0),
        long_drift_alert: val.get_bool("longDriftAlert", false),
        short_drift_alert: val.get_bool("shortDriftAlert", false),
        total_trades_observed: val.get_i64("totalTradesObserved", 0).max(0) as u32,
    }
}

pub fn save_bandit_atomic(path: &Path, b: &BanditCusumState) -> Result<(), String> {
    let mut out = String::with_capacity(512);
    out.push_str("{\"alphaEwmaR\":[");
    for i in 0..NUM_ALPHAS {
        if i > 0 {
            out.push(',');
        }
        push_f64(&mut out, b.alpha_ewma_r[i]);
    }
    out.push_str("],\"alphaCounts\":[");
    for i in 0..NUM_ALPHAS {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&b.alpha_counts[i].to_string());
    }
    out.push_str("],\"effectiveWeights\":[");
    for i in 0..NUM_ALPHAS {
        if i > 0 {
            out.push(',');
        }
        push_f64(&mut out, b.effective_weights[i]);
    }
    out.push_str("],\"longCusumNeg\":");
    push_f64(&mut out, b.long_cusum_neg);
    out.push_str(",\"shortCusumNeg\":");
    push_f64(&mut out, b.short_cusum_neg);
    out.push_str(",\"longDriftAlert\":");
    out.push_str(if b.long_drift_alert { "true" } else { "false" });
    out.push_str(",\"shortDriftAlert\":");
    out.push_str(if b.short_drift_alert { "true" } else { "false" });
    out.push_str(",\"totalTradesObserved\":");
    out.push_str(&b.total_trades_observed.to_string());
    out.push_str("}\n");
    write_text_atomic(path, &out)
}

// ---------------- Request Parsing ----------------

pub fn parse_scan_request(json_str: &str) -> Result<KernelScanRequest, String> {
    let val = parse_json(json_str)?;
    parse_scan_request_val(&val)
}

pub fn parse_scan_request_val(val: &JsonVal) -> Result<KernelScanRequest, String> {
    if val.as_obj().is_none() {
        return Err("Request root must be a JSON object".into());
    }
    let raw_cmd = val.get_str("cmd").unwrap_or("scan").trim().to_ascii_lowercase();
    let cmd = match raw_cmd.as_str() {
        "check-order" => "check_order".to_string(),
        "record-outcome" => "record_outcome".to_string(),
        "" => "scan".to_string(),
        other => other.to_string(),
    };

    let raw_now = val.get_i64("nowMs", 0);
    let explicit_cutoff = val
        .get("cutoffTsMs")
        .or_else(|| val.get("cutoff_ts_ms"))
        .and_then(|v| v.as_i64())
        .filter(|&x| x > 0);
    let now_ms = if raw_now > 0 {
        raw_now
    } else {
        explicit_cutoff.unwrap_or_else(now_epoch_ms)
    };
    let cutoff_ts_ms = explicit_cutoff.or((raw_now > 0).then_some(raw_now));
    let mode = val
        .get_str("mode")
        .or_else(|| val.get_str("triggerMode"))
        .unwrap_or("")
        .trim()
        .to_string();

    let allow_extended_hours_us = val.get_bool("allowExtendedHoursUs", true);
    let target_margin_usd = val
        .get("targetMarginUsd")
        .and_then(|v| v.as_f64())
        .unwrap_or(95.0);
    let default_risk_pct = val
        .get("defaultRiskPct")
        .and_then(|v| v.as_f64())
        .filter(|&x| x > 0.0)
        .unwrap_or(PERP_DEFAULT_RISK_PCT);

    let account = parse_account_state(val.get("account"));
    let positions = parse_positions(val.get("positions"), now_ms);
    let quotes = parse_quotes(val.get("quotes"), now_ms);
    let intel = parse_intel(val.get("intel"));

    let order_val = val.get("order").or_else(|| {
        if cmd == "check_order" && (val.get("instId").is_some() || val.get("action").is_some()) {
            Some(val)
        } else {
            None
        }
    });
    let order = order_val.and_then(parse_order_payload);

    let outcome_val = val.get("outcome").or_else(|| {
        if cmd == "record_outcome" {
            Some(val)
        } else {
            None
        }
    });
    let outcome = outcome_val.and_then(parse_outcome_payload);

    let challengers = match val.get("challengers").and_then(|v| v.as_i64()) {
        Some(c) if c > 0 => (c as usize).max(1),
        _ => 0,
    };
    let days = match val.get("days").and_then(|v| v.as_i64()) {
        Some(d) if d > 0 => (d as usize).max(7),
        _ => 0,
    };
    let promote = val.get_bool("promote", false);

    let floors_path_override = val
        .get_str("floorsPath")
        .or_else(|| val.get_str("immutableFloorsPath"))
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let governance_path_override = val
        .get_str("governancePath")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);

    Ok(KernelScanRequest {
        cmd,
        now_ms,
        cutoff_ts_ms,
        mode,
        allow_extended_hours_us,
        target_margin_usd,
        default_risk_pct,
        account,
        positions,
        quotes,
        intel,
        order,
        outcome,
        challengers,
        days,
        promote,
        floors_path_override,
        governance_path_override,
    })
}

fn parse_account_state(acc_opt: Option<&JsonVal>) -> AccountState {
    let Some(acc) = acc_opt else {
        return AccountState {
            total_eq_usd: 520.0,
            avail_usdt_usd: 520.0,
            unit_nav: 1.0,
            peak_unit_nav: 1.0,
            twr_dd_pct: 0.0,
            kill_switch: false,
            pause_entries: false,
            recent_losses_36h: 0,
            in_flight_open_symbols: Vec::new(),
            used_margin_usd: 0.0,
            consecutive_sl_36h: 0,
            dd20_flatten_paused: false,
            sl_streak_paused: false,
        };
    };
    let total_eq_usd = match acc.get("totalEqUsd") {
        Some(v) => v.as_f64().unwrap_or(0.0),
        None => 520.0,
    };
    let avail_usdt_usd = match acc.get("availUsdtUsd") {
        Some(v) => v.as_f64().unwrap_or(0.0),
        None => total_eq_usd,
    };
    let unit_nav = {
        let u = acc.get_f64("unitNav", 1.0);
        if u > 0.0 { u } else { 1.0 }
    };
    let peak_unit_nav = {
        let p = acc.get_f64("peakUnitNav", unit_nav);
        if p > 0.0 { p.max(unit_nav) } else { unit_nav }
    };
    let mut in_flight = Vec::new();
    if let Some(arr) = acc.get("inFlightOpenSymbols").and_then(|v| v.as_arr()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                let norm = find_instrument(s)
                    .map(|sp| sp.inst_id.to_string())
                    .unwrap_or_else(|| s.to_string());
                if !norm.is_empty() && !in_flight.contains(&norm) {
                    in_flight.push(norm);
                }
            }
        }
    }
    let recent_losses_36h = acc.get_i64("recentLosses36h", 0).max(0) as u32;
    let consecutive_sl_36h = acc
        .get("consecutiveSl36h")
        .or_else(|| acc.get("consecutive_sl_36h"))
        .and_then(|v| v.as_i64())
        .map(|v| v.max(0) as u32)
        .unwrap_or(0);
    let dd20_flatten_paused = acc.get_bool("dd20FlattenPaused", false);
    let sl_streak_paused = acc.get_bool("slStreakPaused", false);

    AccountState {
        total_eq_usd,
        avail_usdt_usd,
        unit_nav,
        peak_unit_nav,
        twr_dd_pct: acc.get_f64("twrDdPct", 0.0).max(0.0),
        kill_switch: acc.get_bool("killSwitch", false),
        pause_entries: acc.get_bool("pauseEntries", false),
        recent_losses_36h,
        in_flight_open_symbols: in_flight,
        used_margin_usd: acc.get_f64("usedMarginUsd", 0.0).max(0.0),
        consecutive_sl_36h,
        dd20_flatten_paused,
        sl_streak_paused,
    }
}

pub fn parse_positions(pos_opt: Option<&JsonVal>, now_ms: i64) -> Vec<OpenPosition> {
    let Some(arr) = pos_opt.and_then(|v| v.as_arr()) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for p in arr {
        let raw_inst = p.get_str("instId").unwrap_or("").trim();
        if raw_inst.is_empty() {
            continue;
        }
        let inst_id = find_instrument(raw_inst)
            .map(|sp| sp.inst_id.to_string())
            .unwrap_or_else(|| raw_inst.to_string());
        let side = p
            .get_str("side")
            .and_then(Side::from_str)
            .unwrap_or(Side::Long);
        let contracts = p
            .get("contracts")
            .or_else(|| p.get("pos"))
            .and_then(|v| v.as_f64())
            .unwrap_or(1.0)
            .abs();
        let entry_px = p
            .get("entryPx")
            .or_else(|| p.get("entry"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let raw_mark = p.get_f64("markPx", 0.0);
        let mark_px = if raw_mark > 0.0 { raw_mark } else { entry_px };
        let current_sl_px = p
            .get("currentSlPx")
            .or_else(|| p.get("slPx"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let current_tp_px = p
            .get("currentTpPx")
            .or_else(|| p.get("tpPx"))
            .and_then(|v| v.as_f64())
            .filter(|&x| x > 0.0);

        let raw_init_r = p.get_f64("initialRiskDistPx", 0.0);
        let initial_risk_dist_px = if raw_init_r > 0.0 {
            raw_init_r
        } else if entry_px > 0.0 && current_sl_px > 0.0 && (entry_px - current_sl_px).abs() > 1e-8 {
            (entry_px - current_sl_px).abs()
        } else {
            (entry_px * 0.025).max(1e-6)
        };

        let raw_best = p.get_f64("bestPx", 0.0);
        let best_px = if raw_best > 0.0 {
            raw_best
        } else if side == Side::Long {
            entry_px.max(mark_px)
        } else if entry_px > 0.0 && mark_px > 0.0 {
            entry_px.min(mark_px)
        } else {
            mark_px
        };

        let raw_worst = p.get_f64("worstPx", 0.0);
        let worst_px = if raw_worst > 0.0 {
            raw_worst
        } else if side == Side::Long {
            if entry_px > 0.0 && mark_px > 0.0 {
                entry_px.min(mark_px)
            } else {
                mark_px
            }
        } else {
            entry_px.max(mark_px)
        };

        let sl_covered_contracts = match p.get("slCoveredContracts") {
            Some(v) => v.as_f64().unwrap_or(0.0).max(0.0),
            None => {
                if current_sl_px > 0.0 {
                    contracts
                } else {
                    0.0
                }
            }
        };

        let opened_raw = p.get_i64("openedAtMs", 0);
        let opened_at_ms = if opened_raw > 0 { opened_raw } else { now_ms };
        let stall_raw = p.get_f64("stallHoursLimit", 16.0);
        let stall_hours_limit = if stall_raw > 0.0 { stall_raw } else { 16.0 };

        let sl_algo_id = p.get_str("slAlgoId").unwrap_or("").to_string();
        let mut sl_algo_ids = Vec::new();
        if let Some(ids_arr) = p.get("slAlgoIds").and_then(|v| v.as_arr()) {
            for item in ids_arr {
                if let Some(s) = item.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() && !sl_algo_ids.iter().any(|x| x == trimmed) {
                        sl_algo_ids.push(trimmed.to_string());
                    }
                }
            }
        }
        if sl_algo_ids.is_empty() && !sl_algo_id.trim().is_empty() {
            sl_algo_ids.push(sl_algo_id.trim().to_string());
        }

        out.push(OpenPosition {
            inst_id,
            side,
            contracts,
            entry_px,
            mark_px,
            current_sl_px,
            current_tp_px,
            initial_risk_dist_px,
            best_px,
            worst_px,
            sl_covered_contracts,
            sl_algo_id,
            partial_harvest_done: p.get_bool("partialHarvestDone", false),
            opened_at_ms,
            profile: p
                .get_str("profile")
                .map(ExitProfile::from_str)
                .unwrap_or(ExitProfile::RunnerPure),
            stall_hours_limit,
            custom_wake_above_px: p
                .get("customWakeAbovePx")
                .and_then(|v| v.as_f64())
                .filter(|&x| x > 0.0),
            custom_wake_below_px: p
                .get("customWakeBelowPx")
                .and_then(|v| v.as_f64())
                .filter(|&x| x > 0.0),
            leverage: p.get_i64("leverage", 0).max(0) as u32,
            margin_usd: p.get_f64("marginUsd", 0.0).max(0.0),
            entry_risk_pct: p.get_f64("entryRiskPct", 0.0).max(0.0),
            genome_id: p.get_str("genomeId").unwrap_or("").to_string(),
            sl_algo_ids,
        });
    }
    out
}

pub fn parse_quotes(
    quotes_opt: Option<&JsonVal>,
    now_ms: i64,
) -> [Option<LiveQuote>; NUM_ACTIVE_SWAPS] {
    let mut out: [Option<LiveQuote>; NUM_ACTIVE_SWAPS] = std::array::from_fn(|_| None);
    let Some(qv) = quotes_opt else {
        return out;
    };
    if let Some(map) = qv.as_obj() {
        for (k, v) in map {
            if let Some(spec) = find_instrument(k) {
                if let Some(lq) = parse_single_quote(spec.inst_id, spec.ct_val, v, now_ms) {
                    out[spec.idx] = Some(lq);
                }
            } else if let Some(inst_str) = v.get_str("instId") {
                if let Some(spec) = find_instrument(inst_str) {
                    if let Some(lq) = parse_single_quote(spec.inst_id, spec.ct_val, v, now_ms) {
                        out[spec.idx] = Some(lq);
                    }
                }
            }
        }
    } else if let Some(arr) = qv.as_arr() {
        for v in arr {
            if let Some(inst_str) = v.get_str("instId") {
                if let Some(spec) = find_instrument(inst_str) {
                    if let Some(lq) = parse_single_quote(spec.inst_id, spec.ct_val, v, now_ms) {
                        out[spec.idx] = Some(lq);
                    }
                }
            }
        }
    }
    out
}

fn parse_single_quote(
    canonical_inst_id: &str,
    ct_val: f64,
    q: &JsonVal,
    now_ms: i64,
) -> Option<LiveQuote> {
    q.as_obj()?;
    let mut mark_px = q.get_f64("markPx", 0.0);
    let mut last_px = q.get_f64("lastPx", 0.0);
    let ref_px = if mark_px > 0.0 { mark_px } else { last_px };

    let (bid1, ask1) = if q.get("bid1").is_none() && q.get("ask1").is_none() && ref_px > 0.0 {
        (ref_px * 0.9999, ref_px * 1.0001)
    } else {
        (q.get_f64("bid1", 0.0), q.get_f64("ask1", 0.0))
    };

    if mark_px <= 0.0 && bid1 > 0.0 && ask1 > 0.0 {
        mark_px = 0.5 * (bid1 + ask1);
    }
    if last_px <= 0.0 {
        last_px = mark_px;
    }
    let open_24h = {
        let o = q.get_f64("open24h", 0.0);
        if o > 0.0 { o } else { last_px }
    };
    let bid_sz1 = q.get_f64("bidSz1", 0.0);
    let ask_sz1 = q.get_f64("askSz1", 0.0);
    let mut depth5_bid_usd = q.get_f64("depth5BidUsd", 0.0);
    let mut depth5_ask_usd = q.get_f64("depth5AskUsd", 0.0);
    if depth5_bid_usd <= 0.0 && depth5_ask_usd <= 0.0 {
        if bid1 > 0.0 && bid_sz1 > 0.0 {
            depth5_bid_usd = bid1 * bid_sz1 * ct_val;
        }
        if ask1 > 0.0 && ask_sz1 > 0.0 {
            depth5_ask_usd = ask1 * ask_sz1 * ct_val;
        }
        if depth5_bid_usd <= 0.0 && depth5_ask_usd <= 0.0 && mark_px > 0.0 {
            depth5_bid_usd = 50_000.0;
            depth5_ask_usd = 50_000.0;
        }
    }

    let ts_raw = q.get_i64("tsMs", 0);
    Some(LiveQuote {
        inst_id: canonical_inst_id.to_string(),
        bid1,
        ask1,
        bid_sz1: if bid_sz1 > 0.0 { bid_sz1 } else { 100.0 },
        ask_sz1: if ask_sz1 > 0.0 { ask_sz1 } else { 100.0 },
        depth5_bid_usd,
        depth5_ask_usd,
        mark_px,
        last_px,
        open_24h,
        funding_rate: q.get_f64("fundingRate", 0.0),
        ts_ms: if ts_raw > 0 { ts_raw } else { now_ms },
    })
}

pub fn parse_intel(intel_opt: Option<&JsonVal>) -> IntelSnapshot {
    let default_asset = AssetFlowIntel {
        smart_money_long_pct: -1.0,
        retail_ls_ratio: 1.0,
        top_pos_ratio: 1.0,
        oi_delta_4h_pct: 0.0,
        taker_buy_1h_pct: 50.0,
        options_pcr: 0.0,
    };
    let mut snap = IntelSnapshot {
        generated_at_ms: 0,
        fear_greed: 50.0,
        assets: [
            default_asset.clone(),
            default_asset.clone(),
            default_asset.clone(),
            default_asset,
        ],
        next_macro_blackout_in_min: -9999,
        next_macro_title: String::new(),
    };
    let Some(iv) = intel_opt else {
        return snap;
    };
    if iv.as_obj().is_none() {
        return snap;
    }
    snap.generated_at_ms = iv.get_i64("generatedAtMs", 0);
    if let Some(fg) = iv.get("fearGreed").and_then(|v| v.as_f64()) {
        if fg > 0.0 {
            snap.fear_greed = fg.clamp(0.0, 100.0);
        }
    }
    snap.next_macro_title = iv.get_str("nextMacroTitle").unwrap_or("").to_string();
    let raw_blackout = iv.get_i64("nextMacroBlackoutInMin", -9999);
    snap.next_macro_blackout_in_min =
        if snap.next_macro_title.trim().is_empty() && raw_blackout == 0 {
            -9999
        } else {
            raw_blackout
        };

    if let Some(assets_val) = iv.get("assets") {
        if let Some(map) = assets_val.as_obj() {
            for (k, av) in map {
                let idx_opt = match k.trim().to_ascii_uppercase().as_str() {
                    "BTC" | "BTC-USDT-SWAP" | "0" => Some(0),
                    "ETH" | "ETH-USDT-SWAP" | "1" => Some(1),
                    "SOL" | "SOL-USDT-SWAP" | "2" => Some(2),
                    "DOGE" | "DOGE-USDT-SWAP" | "3" => Some(3),
                    _ => None,
                };
                if let Some(idx) = idx_opt {
                    snap.assets[idx] = parse_asset_flow_intel(av);
                }
            }
        } else if let Some(arr) = assets_val.as_arr() {
            for (idx, av) in arr.iter().take(4).enumerate() {
                snap.assets[idx] = parse_asset_flow_intel(av);
            }
        }
    }
    snap
}

fn parse_asset_flow_intel(av: &JsonVal) -> AssetFlowIntel {
    let retail = av.get_f64("retailLsRatio", 1.0);
    let top_pos = av.get_f64("topPosRatio", 1.0);
    let oi_delta = av.get_f64("oiDelta4hPct", 0.0);
    let taker = av.get_f64("takerBuy1hPct", 50.0);
    let pcr = av.get_f64("optionsPcr", 0.0);
    let sm = match av.get("smartMoneyLongPct") {
        Some(v) => {
            let x = v.as_f64().unwrap_or(-1.0);
            if x == 0.0
                && av.get_f64("retailLsRatio", 0.0) == 0.0
                && av.get_f64("takerBuy1hPct", 0.0) == 0.0
                && av.get_f64("topPosRatio", 0.0) == 0.0
            {
                -1.0
            } else {
                x
            }
        }
        None => -1.0,
    };
    AssetFlowIntel {
        smart_money_long_pct: sm,
        retail_ls_ratio: if retail > 0.0 { retail } else { 1.0 },
        top_pos_ratio: if top_pos > 0.0 { top_pos } else { 1.0 },
        oi_delta_4h_pct: oi_delta,
        taker_buy_1h_pct: if taker > 0.0 { taker } else { 50.0 },
        options_pcr: pcr,
    }
}

fn parse_order_payload(ov: &JsonVal) -> Option<OrderCheckPayload> {
    ov.as_obj()?;
    let raw_inst = ov.get_str("instId").unwrap_or("").trim();
    let inst_id = find_instrument(raw_inst)
        .map(|s| s.inst_id.to_string())
        .unwrap_or_else(|| raw_inst.to_string());
    let action = ov
        .get_str("action")
        .unwrap_or("OPEN")
        .trim()
        .to_ascii_uppercase();
    let target_margin_usd = ov.get("targetMarginUsd").and_then(|v| v.as_f64());
    let risk_pct = ov.get_f64("riskPct", 0.0);
    let max_lever = ov.get_i64("maxLever", MAX_STANDARD_LEVERAGE as i64).max(1) as u32;
    let is_aplus = ov
        .get("isAPlus")
        .or_else(|| ov.get("isAplus"))
        .or_else(|| ov.get("is_aplus"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    Some(OrderCheckPayload {
        action,
        inst_id,
        side: ov.get_str("side").unwrap_or("long").to_string(),
        limit_px: ov.get_f64("limitPx", 0.0),
        sl_px: ov.get_f64("slPx", 0.0),
        tp_px: ov.get("tpPx").and_then(|v| v.as_f64()).filter(|&x| x > 0.0),
        target_margin_usd,
        risk_pct,
        max_lever,
        close_fraction: ov
            .get("closeFraction")
            .and_then(|v| v.as_f64())
            .filter(|&x| x > 0.0),
        profile: ov.get_str("profile").map(|s| s.to_string()),
        is_aplus,
    })
}

fn parse_outcome_payload(ov: &JsonVal) -> Option<OutcomePayload> {
    ov.as_obj()?;
    let mut alpha_idx = ov
        .get("alphaIdx")
        .or_else(|| ov.get("alpha_idx"))
        .and_then(|v| v.as_i64())
        .unwrap_or(-1);
    if alpha_idx < 0 || (alpha_idx as usize) >= NUM_ALPHAS {
        if let Some(name) = ov.get_str("alpha").or_else(|| ov.get_str("alphaName")) {
            let up = name.trim().to_ascii_uppercase();
            alpha_idx = ALPHA_NAMES
                .iter()
                .position(|&n| n == up)
                .unwrap_or(0) as i64;
        } else {
            alpha_idx = 0;
        }
    }
    let side_is_short = if let Some(b) = ov.get("sideIsShort").and_then(|v| v.as_bool()) {
        b
    } else if let Some(s) = ov.get_str("side") {
        matches!(Side::from_str(s), Some(Side::Short))
    } else {
        false
    };
    let realized_r = ov
        .get("realizedR")
        .or_else(|| ov.get("realized_r"))
        .or_else(|| ov.get("r"))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);

    Some(OutcomePayload {
        alpha_idx: alpha_idx as usize,
        side_is_short,
        realized_r,
    })
}

/// Backward-compatible causal quote filler: treats `now_ms > 0` as causal `cutoff_ts_ms`.
pub fn fill_missing_quotes_from_store(
    quotes: &mut [Option<LiveQuote>; NUM_ACTIVE_SWAPS],
    store: &MarketStore,
    now_ms: i64,
) {
    let cutoff = (now_ms > 0).then_some(now_ms);
    fill_missing_quotes_from_store_causal(quotes, store, now_ms, cutoff);
}

/// Strictly causal quote backfiller (`ts_ms + period_ms <= cutoff_ts_ms`):
/// 1. Scrubs any supplied quote whose `ts_ms > cutoff_ts_ms` so future ticks never leak.
/// 2. Evaluates `15m`, `1H`, and `4H` closed bars up to `cutoff_ts_ms` and selects the timeframe
///    with the maximum closed timestamp (`last_ts + period_ms`), preventing stale `15m` tails from
///    masking fresher `1H`/`4H` history.
pub fn fill_missing_quotes_from_store_causal(
    quotes: &mut [Option<LiveQuote>; NUM_ACTIVE_SWAPS],
    store: &MarketStore,
    now_ms: i64,
    cutoff_ts_ms: Option<i64>,
) {
    for idx in 0..NUM_ACTIVE_SWAPS {
        if let (Some(cutoff), Some(q)) = (cutoff_ts_ms, quotes[idx].as_ref()) {
            if q.ts_ms > cutoff {
                quotes[idx] = None;
            }
        }
        if quotes[idx].is_some() {
            continue;
        }
        let spec = &ACTIVE_SWAPS[idx];
        let candidates: [(Option<&BarSeries>, i64); 3] = [
            (store.bars_15m.get(idx), 900_000),
            (store.bars_1h.get(idx), 3_600_000),
            (store.bars_4h.get(idx), 14_400_000),
        ];

        let mut best_choice: Option<(&BarSeries, i64, usize, i64)> = None;
        for (s_opt, def_period) in candidates {
            let Some(s) = s_opt else { continue };
            let max_len = s.ts_ms.len().min(s.close.len());
            if max_len == 0 {
                continue;
            }
            let period = if s.period_ms > 0 { s.period_ms } else { def_period };
            let end = match cutoff_ts_ms {
                Some(cutoff) => {
                    s.ts_ms[..max_len].partition_point(|&t| t.saturating_add(period) <= cutoff)
                }
                None => max_len,
            };
            if end == 0 {
                continue;
            }
            let last_i = end - 1;
            let px = s.close[last_i];
            if !px.is_finite() || px <= 0.0 {
                continue;
            }
            let close_ts = s.ts_ms[last_i].saturating_add(period);
            let is_fresher = match best_choice {
                None => true,
                Some((_, _, _, best_ts)) => close_ts > best_ts,
            };
            if is_fresher {
                best_choice = Some((s, period, last_i, close_ts));
            }
        }

        let Some((series, period_ms, last_i, close_ts)) = best_choice else {
            continue;
        };
        let px = series.close[last_i];
        let bars_per_24h = (86_400_000 / period_ms.max(1)).max(1) as usize;
        let idx_24h = last_i.saturating_sub(bars_per_24h);
        let open_24h = series
            .close
            .get(idx_24h)
            .copied()
            .filter(|&x| x.is_finite() && x > 0.0)
            .unwrap_or(px);
        let mut funding = 0.0;
        let lookback_funding = last_i.saturating_sub(8);
        for k in (lookback_funding..=last_i).rev() {
            if let Some(&fr) = series.funding_rate.get(k) {
                if fr.is_finite() && fr != 0.0 {
                    funding = fr;
                    break;
                }
            }
        }
        let ts_ms = if close_ts > 0 { close_ts } else { now_ms };
        let half_spread = (px * 0.0001).max(spec.tick_sz * 0.5);

        quotes[idx] = Some(LiveQuote {
            inst_id: spec.inst_id.to_string(),
            bid1: (px - half_spread).max(spec.tick_sz),
            ask1: px + half_spread,
            bid_sz1: 100.0,
            ask_sz1: 100.0,
            depth5_bid_usd: 50_000.0,
            depth5_ask_usd: 50_000.0,
            mark_px: px,
            last_px: px,
            open_24h,
            funding_rate: funding,
            ts_ms,
        });
    }
}

// ---------------- Fast Single-Line JSON Serialization ----------------

#[inline]
pub fn push_f64(out: &mut String, v: f64) {
    if !v.is_finite() || v == 0.0 {
        out.push('0');
        return;
    }
    if v.fract() == 0.0 && v.abs() < 1e15 {
        out.push_str(&format!("{}", v as i64));
        return;
    }
    let formatted = if v.abs() >= 1.0 {
        format!("{:.8}", v)
    } else {
        format!("{:.10}", v)
    };
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        out.push('0');
    } else {
        out.push_str(trimmed);
    }
}

pub fn serialize_sizing_plan_into(out: &mut String, p: &SizingPlan) {
    out.push_str("{\"allowed\":");
    out.push_str(if p.allowed { "true" } else { "false" });
    out.push_str(",\"blockCode\":");
    write_escaped_str(out, &p.block_code);
    out.push_str(",\"blockReason\":");
    write_escaped_str(out, &p.block_reason);
    out.push_str(",\"contracts\":");
    push_f64(out, p.contracts);
    out.push_str(",\"leverage\":");
    out.push_str(&p.leverage.to_string());
    out.push_str(",\"limitPx\":");
    push_f64(out, p.limit_px);
    out.push_str(",\"slPx\":");
    push_f64(out, p.sl_px);
    if let Some(tp) = p.tp_px {
        if tp > 0.0 && tp.is_finite() {
            out.push_str(",\"tpPx\":");
            push_f64(out, tp);
        }
    }
    out.push_str(",\"stopDistPct\":");
    push_f64(out, p.stop_dist_pct);
    out.push_str(",\"notionalUsd\":");
    push_f64(out, p.notional_usd);
    out.push_str(",\"marginUsd\":");
    push_f64(out, p.margin_usd);
    out.push_str(",\"marginLossPct\":");
    push_f64(out, p.margin_loss_pct);
    out.push_str(",\"riskUsd\":");
    push_f64(out, p.risk_usd);
    out.push_str(",\"riskPct\":");
    push_f64(out, p.risk_pct);
    out.push_str(",\"liqPx\":");
    push_f64(out, p.liq_px);
    out.push_str(",\"liqSafetyRatio\":");
    push_f64(out, p.liq_safety_ratio);
    out.push_str(",\"spreadBps\":");
    push_f64(out, p.spread_bps);
    out.push_str(",\"slippageBps\":");
    push_f64(out, p.slippage_bps);
    out.push_str(",\"wideStopWarning\":");
    out.push_str(if p.wide_stop_warning { "true" } else { "false" });
    out.push('}');
}

pub fn serialize_exit_action_into(out: &mut String, a: &ExitAction) {
    out.push_str("{\"instId\":");
    write_escaped_str(out, &a.inst_id);
    out.push_str(",\"kind\":");
    write_escaped_str(out, a.kind.as_str());
    out.push_str(",\"side\":");
    write_escaped_str(out, a.side.as_str());
    if let Some(sl) = a.target_sl_px {
        if sl > 0.0 && sl.is_finite() {
            out.push_str(",\"targetSlPx\":");
            push_f64(out, sl);
        }
    }
    if let Some(cf) = a.close_fraction {
        if cf > 0.0 && cf.is_finite() {
            out.push_str(",\"closeFraction\":");
            push_f64(out, cf);
        }
    }
    out.push_str(",\"curR\":");
    push_f64(out, a.cur_r);
    out.push_str(",\"mfeR\":");
    push_f64(out, a.mfe_r);
    out.push_str(",\"autoExecutable\":");
    out.push_str(if a.auto_executable { "true" } else { "false" });
    out.push_str(",\"reason\":");
    write_escaped_str(out, &a.reason);
    out.push('}');
}

pub fn serialize_candidate_into(out: &mut String, c: &EntryCandidate) {
    out.push_str("{\"instId\":");
    write_escaped_str(out, &c.inst_id);
    out.push_str(",\"group\":");
    write_escaped_str(out, c.group);
    out.push_str(",\"cluster\":");
    write_escaped_str(out, c.cluster);
    out.push_str(",\"side\":");
    write_escaped_str(out, c.side.as_str());
    out.push_str(",\"readiness\":");
    push_f64(out, c.readiness);
    out.push_str(",\"isAPlus\":");
    out.push_str(if c.is_aplus { "true" } else { "false" });
    out.push_str(",\"setupFamily\":");
    write_escaped_str(out, &c.setup_family);
    out.push_str(",\"compositeForecast\":");
    push_f64(out, c.composite_forecast);
    out.push_str(",\"alphaScores\":{");
    for (i, name) in ALPHA_NAMES.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_escaped_str(out, name);
        out.push(':');
        push_f64(out, c.alpha_scores[i]);
    }
    out.push_str("},\"rsRank24\":");
    out.push_str(&c.rs_rank_24.to_string());
    out.push_str(",\"suggestedProfile\":");
    write_escaped_str(out, c.suggested_profile.as_str());
    out.push_str(",\"sizing\":");
    serialize_sizing_plan_into(out, &c.sizing);
    out.push_str(",\"actionable\":");
    out.push_str(if c.actionable { "true" } else { "false" });
    out.push_str(",\"vetoCode\":");
    write_escaped_str(out, &c.veto_code);
    out.push_str(",\"skipReason\":");
    write_escaped_str(out, &c.skip_reason);
    out.push_str(",\"rationale\":");
    write_escaped_str(out, &c.rationale);
    out.push('}');
}

pub fn serialize_scan_response(resp: &KernelScanResponse) -> String {
    let mut out = String::with_capacity(18_432);
    out.push_str("{\"ok\":");
    out.push_str(if resp.ok { "true" } else { "false" });
    if !resp.error.is_empty() {
        out.push_str(",\"error\":");
        write_escaped_str(&mut out, &resp.error);
    }
    out.push_str(",\"elapsedUs\":");
    out.push_str(&resp.elapsed_us.to_string());
    out.push_str(",\"floorsOk\":");
    out.push_str(if resp.floors_ok { "true" } else { "false" });
    out.push_str(",\"floorsSha256\":");
    write_escaped_str(&mut out, &resp.floors_sha256);
    if !resp.active_genome_id.is_empty() {
        out.push_str(",\"activeGenomeId\":");
        write_escaped_str(&mut out, &resp.active_genome_id);
        out.push_str(",\"activeGeneration\":");
        out.push_str(&resp.active_generation.to_string());
    }
    out.push_str(",\"globalRegime\":");
    write_escaped_str(&mut out, &resp.global_regime);
    out.push_str(",\"clusterRegimes\":{");
    for (i, (cid, r_str)) in resp.cluster_regimes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_escaped_str(&mut out, cid.as_str());
        out.push(':');
        write_escaped_str(&mut out, r_str);
    }
    out.push_str("},\"sessionUs\":");
    write_escaped_str(&mut out, &resp.session_us);
    out.push_str(",\"openRiskPct\":");
    push_f64(&mut out, resp.open_risk_pct);
    out.push_str(",\"cryptoBetaLongPct\":");
    push_f64(&mut out, resp.crypto_beta_long_pct);
    out.push_str(",\"cryptoBetaShortPct\":");
    push_f64(&mut out, resp.crypto_beta_short_pct);
    out.push_str(",\"shortDriftAlert\":");
    out.push_str(if resp.short_drift_alert { "true" } else { "false" });
    out.push_str(",\"effectiveWeights\":{");
    for (i, name) in ALPHA_NAMES.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_escaped_str(&mut out, name);
        out.push(':');
        push_f64(&mut out, resp.effective_weights[i]);
    }
    out.push_str("},\"exitActions\":[");
    for (i, act) in resp.exit_actions.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        serialize_exit_action_into(&mut out, act);
    }
    out.push_str("],\"candidates\":[");
    for (i, cand) in resp.candidates.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        serialize_candidate_into(&mut out, cand);
    }
    out.push(']');
    if let Some(ref plan) = resp.order_plan {
        out.push_str(",\"orderPlan\":");
        serialize_sizing_plan_into(&mut out, plan);
    }
    out.push('}');
    out
}

pub fn serialize_wfo_metrics_into(out: &mut String, m: &WfoMetrics) {
    out.push_str("{\"genome\":");
    serialize_genome_into(out, &m.genome);
    out.push_str(",\"trades\":");
    out.push_str(&m.trades.to_string());
    out.push_str(",\"tradesPerWeek\":");
    push_f64(out, m.trades_per_week);
    out.push_str(",\"winRate\":");
    push_f64(out, m.win_rate);
    out.push_str(",\"totalReturnPct\":");
    push_f64(out, m.total_return_pct);
    out.push_str(",\"profitFactor\":");
    push_f64(out, m.profit_factor);
    out.push_str(",\"sharpe\":");
    push_f64(out, m.sharpe);
    out.push_str(",\"maxDdPct\":");
    push_f64(out, m.max_dd_pct);
    out.push_str(",\"avgR\":");
    push_f64(out, m.avg_r);
    out.push_str(",\"jk5Pf\":");
    push_f64(out, m.jk5_pf);
    out.push_str(",\"losoMinReturnPct\":");
    push_f64(out, m.loso_min_return_pct);
    out.push_str(",\"losoPositiveSymbols\":");
    out.push_str(&m.loso_positive_symbols.to_string());
    out.push_str(",\"losoMinPf\":");
    push_f64(out, m.loso_min_pf);
    out.push_str(",\"cscvPbo\":");
    push_f64(out, m.cscv_pbo);
    out.push_str(",\"dsr\":");
    push_f64(out, m.dsr);
    out.push_str(",\"oosTrades\":");
    out.push_str(&m.oos_trades.to_string());
    out.push_str(",\"oosTradesPerWeek\":");
    push_f64(out, m.oos_trades_per_week);
    out.push_str(",\"oosReturnPct\":");
    push_f64(out, m.oos_return_pct);
    out.push_str(",\"oosPf\":");
    push_f64(out, m.oos_pf);
    out.push_str(",\"oosSharpe\":");
    push_f64(out, m.oos_sharpe);
    out.push_str(",\"oosMaxDdPct\":");
    push_f64(out, m.oos_max_dd_pct);
    out.push_str(",\"compositeScore\":");
    push_f64(out, m.composite_score);
    out.push_str(",\"passedGates\":");
    out.push_str(if m.passed_gates { "true" } else { "false" });
    out.push_str(",\"rejectReasons\":[");
    for (i, r) in m.reject_reasons.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_escaped_str(out, r);
    }
    out.push_str("]}");
}

pub fn serialize_wfo_result(
    res: &WfoTournamentResult,
    floors_sha256: &str,
    promoted: bool,
    rolled_back: bool,
    effective_weights: &[f64; NUM_ALPHAS],
    short_drift_alert: bool,
) -> String {
    let elapsed_us = (res.elapsed_ms * 1000.0).round() as i64;
    let challenger_won = res.verdict == "PROMOTE_CHALLENGER";
    let shadow_entered = res.shadow_action == "ENTER_SHADOW";
    let shadow_status_norm = match res.shadow_action.as_str() {
        "ENTER_SHADOW" => "ENTERED",
        "PROMOTE_SHADOW_TO_LIVE" => "PROMOTED",
        "AUTO_ROLLBACK" => "ROLLED_BACK",
        _ => res.shadow_status.as_str(),
    };

    let mut out = String::with_capacity(20_480);
    out.push_str("{\"ok\":true,\"elapsedUs\":");
    out.push_str(&elapsed_us.to_string());
    out.push_str(",\"elapsedMs\":");
    push_f64(&mut out, res.elapsed_ms);
    out.push_str(",\"generatedAtMs\":");
    out.push_str(&now_epoch_ms().to_string());
    out.push_str(",\"floorsOk\":true,\"floorsSha256\":");
    write_escaped_str(&mut out, floors_sha256);
    out.push_str(",\"mode\":");
    write_escaped_str(&mut out, &res.mode);
    out.push_str(",\"cutoffTsMs\":");
    out.push_str(&res.cutoff_ts_ms.to_string());
    out.push_str(",\"lookbackDays\":");
    out.push_str(&res.lookback_days.to_string());
    out.push_str(",\"isDays\":");
    out.push_str(&res.is_days.to_string());
    out.push_str(",\"oosDays\":");
    out.push_str(&res.oos_days.to_string());
    out.push_str(",\"challengersEvaluated\":");
    out.push_str(&res.challengers_evaluated.to_string());
    out.push_str(",\"verdict\":");
    write_escaped_str(&mut out, &res.verdict);
    out.push_str(",\"challengerWon\":");
    out.push_str(if challenger_won { "true" } else { "false" });
    out.push_str(",\"shadowAction\":");
    write_escaped_str(&mut out, &res.shadow_action);
    out.push_str(",\"shadowStatus\":");
    write_escaped_str(&mut out, shadow_status_norm);
    out.push_str(",\"shadowEntered\":");
    out.push_str(if shadow_entered { "true" } else { "false" });
    out.push_str(",\"promoted\":");
    out.push_str(if promoted { "true" } else { "false" });
    out.push_str(",\"rolledBack\":");
    out.push_str(if rolled_back { "true" } else { "false" });
    out.push_str(",\"activeGenome\":");
    serialize_genome_into(&mut out, &res.active_genome);
    out.push_str(",\"incumbent\":");
    serialize_wfo_metrics_into(&mut out, &res.incumbent);
    out.push_str(",\"winner\":");
    serialize_wfo_metrics_into(&mut out, &res.winner);
    out.push_str(",\"topChallengers\":[");
    for (i, c) in res.top_challengers.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        serialize_wfo_metrics_into(&mut out, c);
    }
    out.push_str("],\"paramRecord\":");
    out.push_str(&res.param_record.to_jsonl_line());
    out.push_str(",\"globalRegime\":\"EVOLVE\",\"clusterRegimes\":{},\"sessionUs\":\"EVOLVE\",\"openRiskPct\":0,\"cryptoBetaLongPct\":0,\"cryptoBetaShortPct\":0,\"shortDriftAlert\":");
    out.push_str(if short_drift_alert { "true" } else { "false" });
    out.push_str(",\"effectiveWeights\":{");
    for (i, name) in ALPHA_NAMES.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_escaped_str(&mut out, name);
        out.push(':');
        push_f64(&mut out, effective_weights[i]);
    }
    out.push_str("},\"exitActions\":[],\"candidates\":[]}");
    out
}

fn persist_last_scan_snapshot(path: &Path, now_ms: i64, resp: &KernelScanResponse) {
    let mut out = String::with_capacity(8_192);
    out.push_str("{\"updatedAtMs\":");
    out.push_str(&now_ms.to_string());
    out.push_str(",\"activeGenomeId\":");
    write_escaped_str(&mut out, &resp.active_genome_id);
    out.push_str(",\"activeGeneration\":");
    out.push_str(&resp.active_generation.to_string());
    out.push_str(",\"globalRegime\":");
    write_escaped_str(&mut out, &resp.global_regime);
    out.push_str(",\"sessionUs\":");
    write_escaped_str(&mut out, &resp.session_us);
    out.push_str(",\"openRiskPct\":");
    push_f64(&mut out, resp.open_risk_pct);

    let actionable_cnt = resp
        .candidates
        .iter()
        .filter(|c| c.actionable && c.sizing.allowed)
        .count();
    out.push_str(",\"actionableCount\":");
    out.push_str(&actionable_cnt.to_string());

    out.push_str(",\"topCandidates\":[");
    for (i, c) in resp.candidates.iter().take(8).enumerate() {
        if i > 0 {
            out.push(',');
        }
        serialize_candidate_into(&mut out, c);
    }
    out.push_str("],\"skippedSummary\":{");
    let mut first_skip = true;
    for c in &resp.candidates {
        if c.actionable && c.sizing.allowed {
            continue;
        }
        if !first_skip {
            out.push(',');
        }
        first_skip = false;
        write_escaped_str(&mut out, &c.inst_id);
        out.push(':');
        let reason = if !c.skip_reason.is_empty() {
            c.skip_reason.as_str()
        } else if !c.veto_code.is_empty() {
            c.veto_code.as_str()
        } else if !c.sizing.block_code.is_empty() {
            c.sizing.block_code.as_str()
        } else {
            "BELOW_READINESS_THRESHOLD"
        };
        write_escaped_str(&mut out, reason);
    }
    out.push_str("}}\n");
    let _ = write_text_atomic(path, &out);
}

// ---------------- Stateful Kernel Engine & UDS Server ----------------

pub struct KernelState {
    pub store: Arc<MarketStore>,
    pub sim_matrix: Option<Arc<PrecomputedSimMatrix>>,
    pub genome: Genome,
    pub bandit: BanditCusumState,
    pub shadow: ShadowArenaState,
}

pub struct KernelEngine {
    pub cfg: RpcConfig,
    pub state: RwLock<KernelState>,
}

impl KernelEngine {
    pub fn new(cfg: RpcConfig) -> Self {
        let store = Arc::new(load_store_or_empty(&cfg.bars_dir));
        Self::with_store(cfg, store)
    }

    pub fn new_light(cfg: RpcConfig) -> Self {
        let store = Arc::new(empty_market_store());
        Self::with_store(cfg, store)
    }

    fn with_store(cfg: RpcConfig, store: Arc<MarketStore>) -> Self {
        let genome = load_or_default_genome(&cfg.active_genome_path);
        let mut bandit = load_or_default_bandit(&cfg.bandit_state_path);
        if bandit.total_trades_observed == 0 {
            bandit.effective_weights = genome.weights;
        }
        let mut shadow = load_or_default_shadow_state(&cfg.shadow_state_path);
        shadow.active_genome_id = genome.genome_id.clone();
        Self {
            cfg,
            state: RwLock::new(KernelState {
                store,
                sim_matrix: None,
                genome,
                bandit,
                shadow,
            }),
        }
    }

    pub fn ensure_default_state_files(&self) {
        let guard = match self.state.read() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if !self.cfg.active_genome_path.exists() {
            let _ = save_genome_atomic(&self.cfg.active_genome_path, &guard.genome);
        }
        if !self.cfg.bandit_state_path.exists() {
            let _ = save_bandit_atomic(&self.cfg.bandit_state_path, &guard.bandit);
        }
        if !self.cfg.shadow_state_path.exists() {
            let _ = save_shadow_state_atomic(&self.cfg.shadow_state_path, &guard.shadow);
        }
    }

    fn check_floors(&self, req: Option<&KernelScanRequest>) -> Result<String, String> {
        let floors_path = req
            .and_then(|r| r.floors_path_override.as_deref())
            .unwrap_or(&self.cfg.floors_path);
        let gov_path = match req.and_then(|r| r.governance_path_override.as_deref()) {
            Some(p) => Some(p),
            None => self.cfg.governance_path.as_deref().filter(|p| p.exists()),
        };
        verify_immutable_floors(floors_path, gov_path).map_err(|e| {
            if e.contains("FLOORS_HASH_MISMATCH") {
                e
            } else {
                format!("FLOORS_HASH_MISMATCH: {}", e)
            }
        })
    }

    pub fn handle_json_line(&self, line: &str) -> String {
        let t0 = Instant::now();
        let req = match parse_scan_request(line) {
            Ok(r) => r,
            Err(e) => {
                let resp = KernelScanResponse::empty_error(
                    format!("INVALID_JSON_REQUEST: {}", e),
                    t0.elapsed().as_micros() as i64,
                    false,
                    String::new(),
                );
                return serialize_scan_response(&resp);
            }
        };
        if req.cmd == "evolve" {
            return self.execute_evolve_json(&req, None, t0);
        }
        let resp = self.execute_request(req, t0);
        serialize_scan_response(&resp)
    }

    pub fn execute_request(&self, mut req: KernelScanRequest, t0: Instant) -> KernelScanResponse {
        let floors_sha256 = match self.check_floors(Some(&req)) {
            Ok(h) => h,
            Err(err) => {
                return KernelScanResponse::empty_error(
                    err,
                    t0.elapsed().as_micros() as i64,
                    false,
                    String::new(),
                );
            }
        };

        match req.cmd.as_str() {
            "ping" => {
                let guard = match self.state.read() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                KernelScanResponse {
                    ok: true,
                    error: String::new(),
                    elapsed_us: t0.elapsed().as_micros() as i64,
                    floors_ok: true,
                    floors_sha256,
                    active_genome_id: guard.genome.genome_id.clone(),
                    active_generation: guard.genome.generation,
                    global_regime: "READY".to_string(),
                    cluster_regimes: default_cluster_regimes(),
                    session_us: "READY".to_string(),
                    open_risk_pct: 0.0,
                    crypto_beta_long_pct: 0.0,
                    crypto_beta_short_pct: 0.0,
                    short_drift_alert: guard.bandit.short_drift_alert,
                    effective_weights: guard.bandit.effective_weights,
                    exit_actions: Vec::new(),
                    candidates: Vec::new(),
                    order_plan: None,
                }
            }
            "reload" => {
                let new_store = Arc::new(load_store_or_empty(&self.cfg.bars_dir));
                let new_genome = load_or_default_genome(&self.cfg.active_genome_path);
                let mut new_bandit = load_or_default_bandit(&self.cfg.bandit_state_path);
                if new_bandit.total_trades_observed == 0 {
                    new_bandit.effective_weights = new_genome.weights;
                }
                let mut new_shadow = load_or_default_shadow_state(&self.cfg.shadow_state_path);
                new_shadow.active_genome_id = new_genome.genome_id.clone();

                let (gid, gen_num, ew, sda) = {
                    let mut guard = match self.state.write() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    guard.store = new_store;
                    guard.sim_matrix = None;
                    guard.genome = new_genome;
                    guard.bandit = new_bandit;
                    guard.shadow = new_shadow;
                    (
                        guard.genome.genome_id.clone(),
                        guard.genome.generation,
                        guard.bandit.effective_weights,
                        guard.bandit.short_drift_alert,
                    )
                };
                KernelScanResponse {
                    ok: true,
                    error: String::new(),
                    elapsed_us: t0.elapsed().as_micros() as i64,
                    floors_ok: true,
                    floors_sha256,
                    active_genome_id: gid,
                    active_generation: gen_num,
                    global_regime: "RELOADED".to_string(),
                    cluster_regimes: default_cluster_regimes(),
                    session_us: "RELOADED".to_string(),
                    open_risk_pct: 0.0,
                    crypto_beta_long_pct: 0.0,
                    crypto_beta_short_pct: 0.0,
                    short_drift_alert: sda,
                    effective_weights: ew,
                    exit_actions: Vec::new(),
                    candidates: Vec::new(),
                    order_plan: None,
                }
            }
            "record_outcome" => {
                let Some(outcome) = req.outcome else {
                    return KernelScanResponse::empty_error(
                        "MISSING_OUTCOME_PAYLOAD".into(),
                        t0.elapsed().as_micros() as i64,
                        true,
                        floors_sha256,
                    );
                };
                let (gid, gen_num, bandit_snapshot, err_opt) = {
                    let mut guard = match self.state.write() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    let prior = guard.genome.weights;
                    update_bandit_and_cusum(
                        &mut guard.bandit,
                        outcome.alpha_idx.min(NUM_ALPHAS - 1),
                        outcome.side_is_short,
                        outcome.realized_r,
                        &prior,
                    );
                    guard
                        .shadow
                        .record_live_outcome(outcome.realized_r, req.account.twr_dd_pct);
                    let _ = save_shadow_state_atomic(&self.cfg.shadow_state_path, &guard.shadow);
                    let save_res = save_bandit_atomic(&self.cfg.bandit_state_path, &guard.bandit);
                    (
                        guard.genome.genome_id.clone(),
                        guard.genome.generation,
                        guard.bandit.clone(),
                        save_res.err(),
                    )
                };
                KernelScanResponse {
                    ok: err_opt.is_none(),
                    error: err_opt.unwrap_or_default(),
                    elapsed_us: t0.elapsed().as_micros() as i64,
                    floors_ok: true,
                    floors_sha256,
                    active_genome_id: gid,
                    active_generation: gen_num,
                    global_regime: "OUTCOME_RECORDED".to_string(),
                    cluster_regimes: default_cluster_regimes(),
                    session_us: "OUTCOME_RECORDED".to_string(),
                    open_risk_pct: 0.0,
                    crypto_beta_long_pct: 0.0,
                    crypto_beta_short_pct: 0.0,
                    short_drift_alert: bandit_snapshot.short_drift_alert,
                    effective_weights: bandit_snapshot.effective_weights,
                    exit_actions: Vec::new(),
                    candidates: Vec::new(),
                    order_plan: None,
                }
            }
            "check_order" => {
                let guard = match self.state.read() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                fill_missing_quotes_from_store_causal(
                    &mut req.quotes,
                    &guard.store,
                    req.now_ms,
                    req.cutoff_ts_ms,
                );
                let portfolio_risk = compute_portfolio_risk(&req.account, &req.positions);
                let Some(ref ord) = req.order else {
                    return KernelScanResponse::empty_error(
                        "MISSING_ORDER_PAYLOAD".into(),
                        t0.elapsed().as_micros() as i64,
                        true,
                        floors_sha256,
                    );
                };
                let plan = evaluate_order_check(ord, &req, &portfolio_risk);
                KernelScanResponse {
                    ok: true,
                    error: String::new(),
                    elapsed_us: t0.elapsed().as_micros() as i64,
                    floors_ok: true,
                    floors_sha256,
                    active_genome_id: guard.genome.genome_id.clone(),
                    active_generation: guard.genome.generation,
                    global_regime: "ORDER_CHECK".to_string(),
                    cluster_regimes: default_cluster_regimes(),
                    session_us: "ORDER_CHECK".to_string(),
                    open_risk_pct: portfolio_risk.open_risk_pct,
                    crypto_beta_long_pct: portfolio_risk.crypto_beta_long_pct,
                    crypto_beta_short_pct: portfolio_risk.crypto_beta_short_pct,
                    short_drift_alert: guard.bandit.short_drift_alert,
                    effective_weights: guard.bandit.effective_weights,
                    exit_actions: Vec::new(),
                    candidates: Vec::new(),
                    order_plan: Some(plan),
                }
            }
            "scan" => {
                let guard = match self.state.read() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                let eff_ts_ms = req.cutoff_ts_ms.unwrap_or(req.now_ms);
                if let Some(cutoff) = req.cutoff_ts_ms {
                    if req.intel.generated_at_ms <= 0 || req.intel.generated_at_ms > cutoff {
                        req.intel = parse_intel(None);
                    }
                }
                fill_missing_quotes_from_store_causal(
                    &mut req.quotes,
                    &guard.store,
                    eff_ts_ms,
                    req.cutoff_ts_ms,
                );
                for pos in &mut req.positions {
                    if pos.mark_px <= 0.0 {
                        if let Some(spec) = find_instrument(&pos.inst_id) {
                            if let Some(ref q) = req.quotes[spec.idx] {
                                if q.mark_px > 0.0 {
                                    pos.mark_px = q.mark_px;
                                }
                            }
                        }
                    }
                }

                let portfolio_risk = compute_portfolio_risk(&req.account, &req.positions);
                let alphas = compute_all_alphas(
                    &guard.store,
                    &req.quotes,
                    &req.intel,
                    &guard.genome,
                    req.cutoff_ts_ms,
                );
                let regime = detect_regime_and_session(
                    eff_ts_ms,
                    req.allow_extended_hours_us,
                    &alphas,
                    &req.intel,
                );
                let exit_actions = evaluate_exits_with_account(
                    eff_ts_ms,
                    &req.account,
                    &req.positions,
                    &alphas,
                    &guard.store,
                    &regime,
                    &guard.genome,
                );
                let candidates = rank_entry_candidates_at(
                    &alphas,
                    &req.quotes,
                    &req.intel,
                    &regime,
                    &guard.bandit,
                    &guard.genome,
                    &req.account,
                    &req.positions,
                    &portfolio_risk,
                    req.target_margin_usd,
                    req.default_risk_pct,
                    req.cutoff_ts_ms,
                );
                let order_plan = req
                    .order
                    .as_ref()
                    .map(|ord| evaluate_order_check(ord, &req, &portfolio_risk));

                let resp = KernelScanResponse {
                    ok: true,
                    error: String::new(),
                    elapsed_us: t0.elapsed().as_micros() as i64,
                    floors_ok: true,
                    floors_sha256,
                    active_genome_id: guard.genome.genome_id.clone(),
                    active_generation: guard.genome.generation,
                    global_regime: regime.global_regime,
                    cluster_regimes: regime.cluster_regimes,
                    session_us: regime.session_us,
                    open_risk_pct: portfolio_risk.open_risk_pct,
                    crypto_beta_long_pct: portfolio_risk.crypto_beta_long_pct,
                    crypto_beta_short_pct: portfolio_risk.crypto_beta_short_pct,
                    short_drift_alert: guard.bandit.short_drift_alert,
                    effective_weights: guard.bandit.effective_weights,
                    exit_actions,
                    candidates,
                    order_plan,
                };
                if !self.cfg.last_scan_path.exists() {
                    persist_last_scan_snapshot(&self.cfg.last_scan_path, eff_ts_ms, &resp);
                }
                resp
            }
            other => KernelScanResponse::empty_error(
                format!("UNKNOWN_RPC_CMD: {}", other),
                t0.elapsed().as_micros() as i64,
                true,
                floors_sha256,
            ),
        }
    }

    pub fn execute_evolve_json(
        &self,
        req: &KernelScanRequest,
        out_path_override: Option<&Path>,
        t0: Instant,
    ) -> String {
        let floors_sha256 = match self.check_floors(Some(req)) {
            Ok(h) => h,
            Err(err) => {
                let resp = KernelScanResponse::empty_error(
                    err,
                    t0.elapsed().as_micros() as i64,
                    false,
                    String::new(),
                );
                return serialize_scan_response(&resp);
            }
        };

        let (store_arc, cached_matrix_opt, incumbent, mut next_shadow, bandit_weights, short_drift) =
            {
                let guard = match self.state.read() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                (
                    Arc::clone(&guard.store),
                    guard.sim_matrix.clone(),
                    guard.genome.clone(),
                    guard.shadow.clone(),
                    guard.bandit.effective_weights,
                    guard.bandit.short_drift_alert,
                )
            };

        let mode = if req.mode.trim().is_empty() && req.days >= 180 {
            EvolutionMode::DailyFull
        } else {
            EvolutionMode::from_str(&req.mode)
        };

        let store_has_bars = store_arc.bars_4h.iter().any(|b| !b.is_empty());
        let matrix_arc = if let Some(m) = cached_matrix_opt {
            Some(m)
        } else if store_has_bars {
            let built = Arc::new(PrecomputedSimMatrix::from_store_full(&store_arc));
            let mut guard = match self.state.write() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if guard.sim_matrix.is_none() {
                guard.sim_matrix = Some(Arc::clone(&built));
            }
            guard.sim_matrix.clone()
        } else {
            None
        };

        let result = if let Some(ref mat) = matrix_arc {
            run_evolution_cycle_on_matrix(
                mat,
                &incumbent,
                &mut next_shadow,
                mode,
                req.cutoff_ts_ms,
                req.days,
                req.challengers,
                req.promote,
            )
        } else {
            run_evolution_cycle(
                &self.cfg.bars_dir,
                None,
                &incumbent,
                &mut next_shadow,
                mode,
                req.cutoff_ts_ms,
                req.days,
                req.challengers,
                req.promote,
            )
        };

        let mut promoted = false;
        let mut rolled_back = false;
        let mut final_weights = bandit_weights;

        // Always record traceable evolution round in state/v9/param_history.jsonl
        let _ = append_param_history_jsonl(&self.cfg.param_history_path, &result.param_record);

        if req.promote {
            promoted = result.shadow_action == "PROMOTE_SHADOW_TO_LIVE"
                || (result.active_promoted_or_rolled_back
                    && result.shadow_action != "AUTO_ROLLBACK");
            rolled_back = result.shadow_action == "AUTO_ROLLBACK";

            let mut guard = match self.state.write() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.shadow = next_shadow;
            let _ = save_shadow_state_atomic(&self.cfg.shadow_state_path, &guard.shadow);

            if result.active_promoted_or_rolled_back
                || guard.genome.genome_id != result.active_genome.genome_id
            {
                guard.genome = result.active_genome.clone();
                if guard.bandit.total_trades_observed == 0 {
                    guard.bandit.effective_weights = guard.genome.weights;
                    final_weights = guard.bandit.effective_weights;
                    let _ = save_bandit_atomic(&self.cfg.bandit_state_path, &guard.bandit);
                }
                let _ = save_genome_atomic(&self.cfg.active_genome_path, &guard.genome);
            }
        }

        let json_str = serialize_wfo_result(
            &result,
            &floors_sha256,
            promoted,
            rolled_back,
            &final_weights,
            short_drift,
        );
        let report_path = out_path_override.unwrap_or(&self.cfg.evolution_report_path);
        let mut file_body = json_str.clone();
        file_body.push('\n');
        let _ = write_text_atomic(report_path, &file_body);
        json_str
    }
}

fn rejected_sizing_plan(code: &str, reason: String) -> SizingPlan {
    SizingPlan {
        allowed: false,
        block_code: code.to_string(),
        block_reason: reason,
        ..SizingPlan::default()
    }
}

fn split_block_code_from_err(reason: &str, default_code: &str) -> (String, String) {
    if let Some(colon_idx) = reason.find(':') {
        let prefix = reason[..colon_idx].trim();
        let valid_code = !prefix.is_empty()
            && prefix.len() <= 48
            && prefix
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if valid_code {
            return (prefix.to_string(), reason.to_string());
        }
    }
    (default_code.to_string(), reason.to_string())
}

fn evaluate_order_check(
    ord: &OrderCheckPayload,
    req: &KernelScanRequest,
    portfolio_risk: &crate::risk::PortfolioRiskSnapshot,
) -> SizingPlan {
    let action = ord.action.as_str();
    match action {
        "CLOSE"
        | "FULL_CLOSE"
        | "CLOSE_PERP"
        | "REDUCE"
        | "PARTIAL_CLOSE"
        | "REDUCE_PERP"
        | "MOVE_SL"
        | "REPAIR_SL" => {
            let pos_opt = req.positions.iter().find(|p| p.inst_id == ord.inst_id);
            let new_sl_opt = if ord.sl_px > 0.0 {
                Some(ord.sl_px)
            } else {
                None
            };
            let close_frac = ord.close_fraction.or(
                if matches!(action, "CLOSE" | "FULL_CLOSE" | "CLOSE_PERP") {
                    Some(1.0)
                } else {
                    None
                },
            );
            match validate_risk_reducing_action(
                action,
                &req.account,
                pos_opt,
                new_sl_opt,
                close_frac,
            ) {
                Ok(()) => {
                    let contracts = match (pos_opt, close_frac) {
                        (Some(p), Some(f)) => p.contracts * f.clamp(0.0, 1.0),
                        (Some(p), None) => p.contracts,
                        _ => 0.0,
                    };
                    SizingPlan {
                        allowed: true,
                        contracts,
                        leverage: pos_opt.map(|p| p.leverage.max(1)).unwrap_or(1),
                        limit_px: ord.limit_px,
                        sl_px: ord.sl_px,
                        tp_px: ord.tp_px,
                        ..SizingPlan::default()
                    }
                }
                Err(reason) => {
                    let (code, msg) = split_block_code_from_err(&reason, "RISK_REDUCING_BLOCKED");
                    rejected_sizing_plan(&code, msg)
                }
            }
        }
        "OPEN" | "" => {
            let Some(spec) = find_instrument(&ord.inst_id) else {
                return rejected_sizing_plan(
                    "UNWHITELISTED_INSTRUMENT",
                    format!("Instrument '{}' is not in the 24 whitelisted swaps", ord.inst_id),
                );
            };
            let Some(side) = Side::from_str(&ord.side) else {
                return rejected_sizing_plan(
                    "INVALID_SIDE",
                    format!("Invalid side '{}': expected long or short", ord.side),
                );
            };
            let Some(ref quote) = req.quotes[spec.idx] else {
                return rejected_sizing_plan(
                    "MISSING_LIVE_QUOTE",
                    format!("No live quote or bar price available for {}", spec.inst_id),
                );
            };
            let desired_limit_px = if ord.limit_px > 0.0 {
                Some(ord.limit_px)
            } else {
                None
            };
            let target_margin_usd = ord.target_margin_usd.unwrap_or(req.target_margin_usd);
            let risk_pct_cap = if ord.risk_pct > 0.0 {
                ord.risk_pct
            } else {
                req.default_risk_pct
            };
            solve_entry_sizing(
                spec,
                side,
                quote,
                desired_limit_px,
                ord.sl_px,
                ord.tp_px,
                target_margin_usd,
                risk_pct_cap,
                ord.is_aplus,
                ord.max_lever,
                &req.account,
                &req.positions,
                portfolio_risk,
            )
        }
        other => rejected_sizing_plan(
            "INVALID_ORDER_ACTION",
            format!("Unsupported order action '{}'", other),
        ),
    }
}

// ---------------- Persistent Unix Domain Socket Server ----------------

fn shorten_socket_path(socket_path: &Path) -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        if let Ok(rel) = socket_path.strip_prefix(&cwd) {
            if !rel.as_os_str().is_empty()
                && rel.as_os_str().len() < socket_path.as_os_str().len()
            {
                return rel.to_path_buf();
            }
        }
    }
    socket_path.to_path_buf()
}

pub fn serve_uds(socket_path: &Path, engine: Arc<KernelEngine>) -> Result<(), String> {
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                format!("Failed to create socket parent dir {}: {}", parent.display(), e)
            })?;
        }
    }
    let bind_path = shorten_socket_path(socket_path);
    let _ = fs::remove_file(socket_path);
    let _ = fs::remove_file(&bind_path);

    // Fail-closed boot check on immutable floors before opening socket
    engine.check_floors(None)?;
    engine.ensure_default_state_files();

    let listener = UnixListener::bind(&bind_path)
        .map_err(|e| format!("Failed to bind Unix socket {}: {}", bind_path.display(), e))?;

    for stream_res in listener.incoming() {
        match stream_res {
            Ok(stream) => {
                let eng = Arc::clone(&engine);
                std::thread::spawn(move || {
                    handle_uds_client(stream, eng);
                });
            }
            Err(_) => continue,
        }
    }
    Ok(())
}

fn handle_uds_client(mut stream: UnixStream, engine: Arc<KernelEngine>) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(read_clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(16_384, read_clone);
    let mut line = String::with_capacity(8_192);
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break, // EOF
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let mut resp_json = engine.handle_json_line(trimmed);
                resp_json.push('\n');
                if stream.write_all(resp_json.as_bytes()).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redteam_148_unstamped_and_future_intel_scrubbed_under_cutoff_and_outcome_updates_shadow() {
        let tmp_dir = std::env::temp_dir().join(format!("v10_rpc_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        let state_dir = tmp_dir.join("state");
        let bars_dir = tmp_dir.join("bars");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&bars_dir).unwrap();

        let floors_path = PathBuf::from("../scripts/immutable_floors.mjs");
        let eff_floors = if floors_path.exists() {
            floors_path
        } else {
            PathBuf::from("scripts/immutable_floors.mjs")
        };

        let cfg = RpcConfig::new(bars_dir, state_dir, eff_floors, None);
        let engine = KernelEngine::new_light(cfg);

        // Put shadow into post-promo probation (`previous_live_genome = Some(...)`)
        {
            let mut guard = engine.state.write().unwrap();
            guard.shadow.previous_live_genome = Some(Genome::default());
        }

        // 1) record_outcome carries `account.twrDdPct` into `shadow.record_live_outcome`
        let rec_line = r#"{"cmd":"record_outcome","nowMs":1760000000000,"account":{"totalEqUsd":940,"availUsdtUsd":940,"twrDdPct":6.25},"outcome":{"alphaIdx":4,"sideIsShort":true,"realizedR":-0.85}}"#;
        let rec_resp = engine.handle_json_line(rec_line);
        assert!(rec_resp.contains("\"ok\":true"), "record_outcome failed: {}", rec_resp);
        {
            let guard = engine.state.read().unwrap();
            assert_eq!(guard.shadow.post_promo_live_trades, 1);
            assert!((guard.shadow.post_promo_live_cum_r - (-0.85)).abs() < 1e-9);
            assert!((guard.shadow.post_promo_live_dd_pct - 6.25).abs() < 1e-9);
        }

        // 2) Unstamped (`generatedAtMs: 0`) extreme-fear intel must produce identical scan output to neutral intel under `cutoffTsMs`
        let cutoff = 1_760_000_000_000_i64;
        let unstamped_intel_scan = format!(
            r#"{{"cmd":"scan","nowMs":{c},"cutoffTsMs":{c},"quotes":{{"SOL-USDT-SWAP":{{"bid1":189.9,"ask1":190.1,"markPx":190,"lastPx":190,"open24h":210,"tsMs":{c}}}}},"intel":{{"generatedAtMs":0,"fearGreed":8.0,"assets":{{"SOL":{{"smartMoneyLongPct":88.0,"retailLsRatio":0.4}}}}}}}}"#,
            c = cutoff
        );
        let neutral_scan = format!(
            r#"{{"cmd":"scan","nowMs":{c},"cutoffTsMs":{c},"quotes":{{"SOL-USDT-SWAP":{{"bid1":189.9,"ask1":190.1,"markPx":190,"lastPx":190,"open24h":210,"tsMs":{c}}}}}}}"#,
            c = cutoff
        );
        let r_unstamped = parse_json(&engine.handle_json_line(&unstamped_intel_scan)).unwrap();
        let r_neutral = parse_json(&engine.handle_json_line(&neutral_scan)).unwrap();
        assert_eq!(
            r_unstamped.get("candidates"),
            r_neutral.get("candidates"),
            "unstamped intel leaked into historical cutoffTsMs scan!"
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
