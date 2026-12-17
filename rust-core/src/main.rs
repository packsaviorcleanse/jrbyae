// 📡 free trading signals — daily picks: https://194-242-56-10.sslip.io/m/gh
//! AETHER-V9 Quantitative Signal, Exit, Risk & 18-Core Parallel WFO Kernel CLI & UDS Server.
//! Pure Rust `std`, zero external dependencies, strict CLI flag validation (`P23` fix).

pub mod types;
pub mod json;
pub mod sha256;
pub mod storage;
pub mod indicators;
pub mod alphas;
pub mod risk;
pub mod regime;
pub mod exits;
pub mod wfo;
pub mod rpc;

use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::time::Instant;

use crate::json::{parse_json, write_escaped_str};
use crate::rpc::{
    fill_missing_quotes_from_store, now_epoch_ms, parse_intel, parse_positions, parse_quotes,
    parse_scan_request, push_f64, serialize_scan_response, serve_uds, KernelEngine,
    KernelScanRequest, OrderCheckPayload, RpcConfig,
};
use crate::sha256::verify_immutable_floors;
use crate::storage::migrate_legacy_candles;
use crate::types::{
    AccountState, ExitProfile, OpenPosition, Side, ACTIVE_SWAPS, NUM_ACTIVE_SWAPS,
    PERP_DEFAULT_RISK_PCT,
};

const EXIT_RUNTIME_ERR: i32 = 1;
const EXIT_CLI_USAGE_ERR: i32 = 2;

fn usage_text() -> &'static str {
    "Usage: v9-kernel <subcommand> [options]

Subcommands:
  migrate-legacy [--legacy-dir data/candles] [--bars-dir data/v9/bars] [--manifest data/v9/manifest.json]
  scan           [--bars-dir data/v9/bars] [--req-file <json>] [--cutoff-ts-ms <ms>] [--json] [--state-dir state/v9] [--floors-path <path>]
  check-order    --req-file <json> [--bars-dir data/v9/bars] [--cutoff-ts-ms <ms>] [--json] [--state-dir state/v9] [--floors-path <path>]
  evolve         [--bars-dir data/v9/bars] [--mode rolling_4h|daily_full|regime_shift] [--cutoff-ts-ms <ms>] [--days 180] [--challengers 64] [--promote] [--out state/v9/evolution_latest.json]
  serve          [--bars-dir data/v9/bars] [--socket state/v9/kernel.sock] [--state-dir state/v9] [--floors-path <path>]
  bench          [--bars-dir data/v9/bars] [--days 180] [--challengers 64] [--iterations 100]

Strict Flag Policy (P23): Unknown flags or missing flag values exit immediately with code 2."
}

fn detect_workspace_root() -> PathBuf {
    if Path::new("scripts/immutable_floors.mjs").exists() {
        return PathBuf::from(".");
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            if let Some(root) = bin_dir.parent() {
                if root.join("scripts/immutable_floors.mjs").exists() {
                    return root.to_path_buf();
                }
            }
        }
    }
    PathBuf::from(".")
}

fn root_join(root: &Path, rel: &str) -> PathBuf {
    if root == Path::new(".") {
        PathBuf::from(rel)
    } else {
        root.join(rel)
    }
}

fn default_floors_and_gov(
    root: &Path,
    explicit_floors: Option<PathBuf>,
    explicit_gov: Option<PathBuf>,
) -> (PathBuf, Option<PathBuf>) {
    let env_floors = env::var("V9_FLOORS_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let floors_path = explicit_floors
        .or(env_floors)
        .unwrap_or_else(|| root_join(root, "scripts/immutable_floors.mjs"));
    let gov_path = match explicit_gov {
        Some(p) => Some(p),
        None => {
            let candidate = root_join(root, "state/governance.json");
            if candidate.exists() {
                Some(candidate)
            } else {
                None
            }
        }
    };
    (floors_path, gov_path)
}

/// Splits `--flag=val` into `("--flag", Some("val"))`, or `("--flag", None)`.
fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") {
        if let Some(eq_idx) = arg.find('=') {
            return (&arg[..eq_idx], Some(&arg[eq_idx + 1..]));
        }
    }
    (arg, None)
}

/// Strict next-value consumer: errors if missing OR if value looks like another `--flag` (unless `-` for stdin).
fn take_flag_val(
    flag: &str,
    inline: Option<&str>,
    args: &[String],
    idx: &mut usize,
) -> Result<String, String> {
    if let Some(v) = inline {
        if v.is_empty() {
            return Err(format!("Flag '{}' cannot have an empty value", flag));
        }
        return Ok(v.to_string());
    }
    if *idx + 1 >= args.len() {
        return Err(format!("Flag '{}' requires a value", flag));
    }
    let next = &args[*idx + 1];
    if next.starts_with("--") || (next.starts_with('-') && next != "-") {
        return Err(format!(
            "Flag '{}' requires a value, but got flag '{}'",
            flag, next
        ));
    }
    *idx += 1;
    Ok(next.clone())
}

fn ensure_no_inline_val(flag: &str, inline: Option<&str>) -> Result<bool, String> {
    match inline {
        None => Ok(true),
        Some("true") | Some("1") => Ok(true),
        Some("false") | Some("0") => Ok(false),
        Some(other) => Err(format!(
            "Boolean flag '{}' does not accept value '{}'",
            flag, other
        )),
    }
}

fn parse_usize_arg(flag: &str, raw: &str) -> Result<usize, String> {
    raw.parse::<usize>()
        .map_err(|_| format!("Invalid positive integer '{}' for '{}'", raw, flag))
}

fn parse_i64_arg(flag: &str, raw: &str) -> Result<i64, String> {
    raw.parse::<i64>()
        .map_err(|_| format!("Invalid integer '{}' for '{}'", raw, flag))
}

fn read_req_input(path_or_dash: &str) -> Result<String, String> {
    if path_or_dash == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("Failed reading stdin: {}", e))?;
        Ok(buf)
    } else {
        fs::read_to_string(path_or_dash)
            .map_err(|e| format!("Failed reading '{}': {}", path_or_dash, e))
    }
}

fn build_local_scan_request(root: &Path, state_dir: &Path) -> KernelScanRequest {
    let now_ms = now_epoch_ms();
    let mut quotes = std::array::from_fn(|_| None);
    let mut intel = parse_intel(None);
    let live_market_path = state_dir.join("live_market.json");
    if let Ok(raw) = fs::read_to_string(&live_market_path) {
        if let Ok(val) = parse_json(&raw) {
            quotes = parse_quotes(val.get("quotes"), now_ms);
            intel = parse_intel(val.get("intel"));
        }
    }

    let mut positions: Vec<OpenPosition> = Vec::new();
    let positions_path = state_dir.join("positions.json");
    if let Ok(raw) = fs::read_to_string(&positions_path) {
        if let Ok(val) = parse_json(&raw) {
            if val.as_arr().is_some() {
                positions = parse_positions(Some(&val), now_ms);
            } else {
                positions = parse_positions(val.get("positions"), now_ms);
            }
        }
    }

    let kill_switch = root_join(root, "state/KILL_SWITCH").exists();
    let pause_entries = root_join(root, "state/PAUSE_ENTRIES").exists();

    KernelScanRequest {
        cmd: "scan".to_string(),
        now_ms,
        cutoff_ts_ms: None,
        mode: String::new(),
        allow_extended_hours_us: true,
        target_margin_usd: 95.0,
        default_risk_pct: PERP_DEFAULT_RISK_PCT,
        account: AccountState {
            total_eq_usd: 520.0,
            avail_usdt_usd: 520.0,
            unit_nav: 1.0,
            peak_unit_nav: 1.0,
            twr_dd_pct: 0.0,
            kill_switch,
            pause_entries,
            recent_losses_36h: 0,
            in_flight_open_symbols: Vec::new(),
            used_margin_usd: 0.0,
            consecutive_sl_36h: 0,
            dd20_flatten_paused: false,
            sl_streak_paused: false,
        },
        positions,
        quotes,
        intel,
        order: None,
        outcome: None,
        challengers: 0,
        days: 0,
        promote: false,
        floors_path_override: None,
        governance_path_override: None,
    }
}

fn cmd_migrate_legacy(root: &Path, args: &[String]) -> Result<i32, (i32, String)> {
    let mut legacy_dir = root_join(root, "data/candles");
    let mut bars_dir = root_join(root, "data/v9/bars");
    let mut manifest_path = root_join(root, "data/v9/manifest.json");
    let mut _json_mode = false;

    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            "--legacy-dir" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                legacy_dir = PathBuf::from(v);
            }
            "--bars-dir" | "--out-dir" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                bars_dir = PathBuf::from(v);
            }
            "--manifest" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                manifest_path = PathBuf::from(v);
            }
            "--json" => {
                _json_mode = ensure_no_inline_val(flag, inline)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
            }
            "--help" | "-h" => {
                println!("{}", usage_text());
                return Ok(0);
            }
            other => {
                return Err((
                    EXIT_CLI_USAGE_ERR,
                    format!("Unknown flag or argument '{}' for migrate-legacy", other),
                ));
            }
        }
        i += 1;
    }

    let t0 = Instant::now();
    let files_written = migrate_legacy_candles(&legacy_dir, &bars_dir, &manifest_path)
        .map_err(|e| (EXIT_RUNTIME_ERR, e))?;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut out = String::with_capacity(256);
    out.push_str("{\"ok\":true,\"filesWritten\":");
    out.push_str(&files_written.to_string());
    out.push_str(",\"elapsedMs\":");
    push_f64(&mut out, elapsed_ms);
    out.push_str(",\"legacyDir\":");
    write_escaped_str(&mut out, &legacy_dir.to_string_lossy());
    out.push_str(",\"barsDir\":");
    write_escaped_str(&mut out, &bars_dir.to_string_lossy());
    out.push_str(",\"manifest\":");
    write_escaped_str(&mut out, &manifest_path.to_string_lossy());
    out.push('}');
    println!("{}", out);
    Ok(0)
}

fn cmd_scan(root: &Path, args: &[String]) -> Result<i32, (i32, String)> {
    let mut bars_dir = root_join(root, "data/v9/bars");
    let mut state_dir = root_join(root, "state/v9");
    let mut req_file: Option<String> = None;
    let mut cutoff_ts_ms: Option<i64> = None;
    let mut explicit_floors: Option<PathBuf> = None;
    let mut explicit_gov: Option<PathBuf> = None;
    let mut _json_mode = true;

    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            "--bars-dir" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                bars_dir = PathBuf::from(v);
            }
            "--state-dir" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                state_dir = PathBuf::from(v);
            }
            "--req-file" | "--state-file" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                req_file = Some(v);
            }
            "--cutoff-ts-ms" | "--now-ms" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                let ts = parse_i64_arg(flag, &v).map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                if ts > 0 {
                    cutoff_ts_ms = Some(ts);
                }
            }
            "--floors-path" | "--floors" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                explicit_floors = Some(PathBuf::from(v));
            }
            "--governance-path" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                explicit_gov = Some(PathBuf::from(v));
            }
            "--json" => {
                _json_mode = ensure_no_inline_val(flag, inline)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
            }
            "--help" | "-h" => {
                println!("{}", usage_text());
                return Ok(0);
            }
            other => {
                return Err((
                    EXIT_CLI_USAGE_ERR,
                    format!("Unknown flag or argument '{}' for scan", other),
                ));
            }
        }
        i += 1;
    }

    let (floors_path, gov_path) = default_floors_and_gov(root, explicit_floors, explicit_gov);
    let cfg = RpcConfig::new(bars_dir, state_dir.clone(), floors_path, gov_path);
    let engine = KernelEngine::new(cfg);

    let t0 = Instant::now();
    let mut req = if let Some(ref rf) = req_file {
        let raw = read_req_input(rf).map_err(|e| (EXIT_RUNTIME_ERR, e))?;
        let mut parsed = parse_scan_request(&raw).map_err(|e| (EXIT_RUNTIME_ERR, e))?;
        if parsed.cmd.is_empty() {
            parsed.cmd = "scan".to_string();
        }
        parsed
    } else {
        build_local_scan_request(root, &state_dir)
    };
    if let Some(ts) = cutoff_ts_ms {
        req.cutoff_ts_ms = Some(ts);
        req.now_ms = ts;
    }

    if req.cmd == "evolve" {
        let out_json = engine.execute_evolve_json(&req, None, t0);
        println!("{}", out_json);
        if out_json.contains("\"ok\":false") {
            return Ok(EXIT_RUNTIME_ERR);
        }
        return Ok(0);
    }

    let resp = engine.execute_request(req, t0);
    println!("{}", serialize_scan_response(&resp));
    if !resp.ok {
        eprintln!("v9-kernel scan error: {}", resp.error);
        return Ok(EXIT_RUNTIME_ERR);
    }
    Ok(0)
}

fn cmd_check_order(root: &Path, args: &[String]) -> Result<i32, (i32, String)> {
    let mut bars_dir = root_join(root, "data/v9/bars");
    let mut state_dir = root_join(root, "state/v9");
    let mut req_file: Option<String> = None;
    let mut inline_json: Option<String> = None;
    let mut cutoff_ts_ms: Option<i64> = None;
    let mut explicit_floors: Option<PathBuf> = None;
    let mut explicit_gov: Option<PathBuf> = None;
    let mut _json_mode = true;

    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            "--req-file" | "--state-file" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                req_file = Some(v);
            }
            "--cutoff-ts-ms" | "--now-ms" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                let ts = parse_i64_arg(flag, &v).map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                if ts > 0 {
                    cutoff_ts_ms = Some(ts);
                }
            }
            "--bars-dir" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                bars_dir = PathBuf::from(v);
            }
            "--state-dir" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                state_dir = PathBuf::from(v);
            }
            "--floors-path" | "--floors" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                explicit_floors = Some(PathBuf::from(v));
            }
            "--governance-path" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                explicit_gov = Some(PathBuf::from(v));
            }
            "--json" => {
                _json_mode = ensure_no_inline_val(flag, inline)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
            }
            "--help" | "-h" => {
                println!("{}", usage_text());
                return Ok(0);
            }
            other if !other.starts_with('-') && other.trim_start().starts_with('{') && inline_json.is_none() => {
                inline_json = Some(other.to_string());
            }
            other => {
                return Err((
                    EXIT_CLI_USAGE_ERR,
                    format!("Unknown flag or argument '{}' for check-order", other),
                ));
            }
        }
        i += 1;
    }

    let raw_json = if let Some(ref rf) = req_file {
        read_req_input(rf).map_err(|e| (EXIT_RUNTIME_ERR, e))?
    } else if let Some(raw) = inline_json {
        raw
    } else {
        return Err((
            EXIT_CLI_USAGE_ERR,
            "check-order requires --req-file <json> (or inline JSON object)".to_string(),
        ));
    };

    let (floors_path, gov_path) = default_floors_and_gov(root, explicit_floors, explicit_gov);
    let cfg = RpcConfig::new(bars_dir, state_dir, floors_path, gov_path);
    let engine = KernelEngine::new(cfg);

    let t0 = Instant::now();
    let mut req = parse_scan_request(&raw_json).map_err(|e| (EXIT_RUNTIME_ERR, e))?;
    req.cmd = "check_order".to_string();
    if let Some(ts) = cutoff_ts_ms {
        req.cutoff_ts_ms = Some(ts);
        req.now_ms = ts;
    }
    let resp = engine.execute_request(req, t0);
    println!("{}", serialize_scan_response(&resp));
    if !resp.ok {
        eprintln!("v9-kernel check-order error: {}", resp.error);
        return Ok(EXIT_RUNTIME_ERR);
    }
    Ok(0)
}

fn cmd_evolve(root: &Path, args: &[String]) -> Result<i32, (i32, String)> {
    let mut bars_dir = root_join(root, "data/v9/bars");
    let mut state_dir = root_join(root, "state/v9");
    let mut days: usize = 0;
    let mut challengers: usize = 0;
    let mut mode = String::new();
    let mut cutoff_ts_ms: Option<i64> = None;
    let mut promote = false;
    let mut out_path: Option<PathBuf> = None;
    let mut explicit_floors: Option<PathBuf> = None;
    let mut explicit_gov: Option<PathBuf> = None;
    let mut _json_mode = true;

    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            "--bars-dir" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                bars_dir = PathBuf::from(v);
            }
            "--state-dir" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                state_dir = PathBuf::from(v);
            }
            "--days" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                days = parse_usize_arg(flag, &v)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?
                    .max(7);
            }
            "--challengers" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                challengers = parse_usize_arg(flag, &v)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?
                    .max(1);
            }
            "--mode" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                let norm = v.trim().to_ascii_lowercase();
                if !matches!(
                    norm.as_str(),
                    "rolling_4h" | "daily_full" | "regime_shift" | "daily" | "regime"
                ) {
                    return Err((
                        EXIT_CLI_USAGE_ERR,
                        format!(
                            "Invalid --mode '{}' (expected rolling_4h|daily_full|regime_shift)",
                            v
                        ),
                    ));
                }
                mode = norm;
            }
            "--cutoff-ts-ms" | "--now-ms" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                let ts = parse_i64_arg(flag, &v).map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                if ts > 0 {
                    cutoff_ts_ms = Some(ts);
                }
            }
            "--promote" => {
                promote = ensure_no_inline_val(flag, inline)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
            }
            "--out" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                out_path = Some(PathBuf::from(v));
            }
            "--floors-path" | "--floors" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                explicit_floors = Some(PathBuf::from(v));
            }
            "--governance-path" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                explicit_gov = Some(PathBuf::from(v));
            }
            "--json" => {
                _json_mode = ensure_no_inline_val(flag, inline)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
            }
            "--help" | "-h" => {
                println!("{}", usage_text());
                return Ok(0);
            }
            other => {
                return Err((
                    EXIT_CLI_USAGE_ERR,
                    format!("Unknown flag or argument '{}' for evolve", other),
                ));
            }
        }
        i += 1;
    }

    let (floors_path, gov_path) = default_floors_and_gov(root, explicit_floors, explicit_gov);
    let cfg = RpcConfig::new(bars_dir, state_dir.clone(), floors_path, gov_path);
    let engine = KernelEngine::new_light(cfg);

    let mut req = build_local_scan_request(root, &state_dir);
    req.cmd = "evolve".to_string();
    req.days = days;
    req.challengers = challengers;
    req.mode = mode;
    if let Some(ts) = cutoff_ts_ms {
        req.cutoff_ts_ms = Some(ts);
        req.now_ms = ts;
    }
    req.promote = promote;

    let t0 = Instant::now();
    let out_json = engine.execute_evolve_json(&req, out_path.as_deref(), t0);
    println!("{}", out_json);
    if out_json.contains("\"ok\":false") {
        eprintln!("v9-kernel evolve failed floors check");
        return Ok(EXIT_RUNTIME_ERR);
    }
    Ok(0)
}

fn cmd_serve(root: &Path, args: &[String]) -> Result<i32, (i32, String)> {
    let mut bars_dir = root_join(root, "data/v9/bars");
    let mut state_dir = root_join(root, "state/v9");
    let mut socket_path = root_join(root, "state/v9/kernel.sock");
    let mut explicit_floors: Option<PathBuf> = None;
    let mut explicit_gov: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            "--bars-dir" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                bars_dir = PathBuf::from(v);
            }
            "--state-dir" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                state_dir = PathBuf::from(v);
            }
            "--socket" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                socket_path = PathBuf::from(v);
            }
            "--floors-path" | "--floors" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                explicit_floors = Some(PathBuf::from(v));
            }
            "--governance-path" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                explicit_gov = Some(PathBuf::from(v));
            }
            "--help" | "-h" => {
                println!("{}", usage_text());
                return Ok(0);
            }
            other => {
                return Err((
                    EXIT_CLI_USAGE_ERR,
                    format!("Unknown flag or argument '{}' for serve", other),
                ));
            }
        }
        i += 1;
    }

    let (floors_path, gov_path) = default_floors_and_gov(root, explicit_floors, explicit_gov);
    let cfg = RpcConfig::new(bars_dir, state_dir, floors_path, gov_path);
    let engine = Arc::new(KernelEngine::new(cfg));
    serve_uds(&socket_path, engine).map_err(|e| (EXIT_RUNTIME_ERR, e))?;
    Ok(0)
}

fn cmd_bench(root: &Path, args: &[String]) -> Result<i32, (i32, String)> {
    let mut bars_dir = root_join(root, "data/v9/bars");
    let mut state_dir = root_join(root, "state/v9");
    let mut days: usize = 180;
    let mut challengers: usize = 64;
    let mut iterations: usize = 100;
    let mut explicit_floors: Option<PathBuf> = None;
    let mut explicit_gov: Option<PathBuf> = None;
    let mut _json_mode = true;

    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            "--bars-dir" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                bars_dir = PathBuf::from(v);
            }
            "--state-dir" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                state_dir = PathBuf::from(v);
            }
            "--days" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                days = parse_usize_arg(flag, &v)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?
                    .max(7);
            }
            "--challengers" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                challengers = parse_usize_arg(flag, &v)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?
                    .max(1);
            }
            "--iterations" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                iterations = parse_usize_arg(flag, &v)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?
                    .max(1);
            }
            "--floors-path" | "--floors" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                explicit_floors = Some(PathBuf::from(v));
            }
            "--governance-path" => {
                let v = take_flag_val(flag, inline, args, &mut i)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
                explicit_gov = Some(PathBuf::from(v));
            }
            "--json" => {
                _json_mode = ensure_no_inline_val(flag, inline)
                    .map_err(|e| (EXIT_CLI_USAGE_ERR, e))?;
            }
            "--help" | "-h" => {
                println!("{}", usage_text());
                return Ok(0);
            }
            other => {
                return Err((
                    EXIT_CLI_USAGE_ERR,
                    format!("Unknown flag or argument '{}' for bench", other),
                ));
            }
        }
        i += 1;
    }

    let (floors_path, gov_path) = default_floors_and_gov(root, explicit_floors, explicit_gov);
    let floors_sha256 = verify_immutable_floors(&floors_path, gov_path.as_deref())
        .map_err(|e| (EXIT_RUNTIME_ERR, format!("FLOORS_HASH_MISMATCH: {}", e)))?;

    let t_load = Instant::now();
    let cfg = RpcConfig::new(bars_dir, state_dir.clone(), floors_path, gov_path);
    let engine = KernelEngine::new(cfg);
    let store_load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

    let mut base_req = build_local_scan_request(root, &state_dir);
    let total_bars = {
        let guard = match engine.state.read() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        fill_missing_quotes_from_store(&mut base_req.quotes, &guard.store, base_req.now_ms);
        let mut count = 0usize;
        for idx in 0..NUM_ACTIVE_SWAPS {
            count += guard.store.bars_15m.get(idx).map(|s| s.len()).unwrap_or(0);
            count += guard.store.bars_1h.get(idx).map(|s| s.len()).unwrap_or(0);
            count += guard.store.bars_4h.get(idx).map(|s| s.len()).unwrap_or(0);
        }
        count
    };

    // Add realistic benchmark open position if flat so exits engine is benchmarked too
    if base_req.positions.is_empty() {
        if let Some(ref q) = base_req.quotes[0] {
            let entry = q.mark_px * 0.985;
            let r_dist = (q.mark_px * 0.02).max(1.0);
            base_req.positions.push(OpenPosition {
                inst_id: ACTIVE_SWAPS[0].inst_id.to_string(),
                side: Side::Long,
                contracts: 0.05,
                entry_px: entry,
                mark_px: q.mark_px,
                current_sl_px: entry - r_dist,
                current_tp_px: None,
                initial_risk_dist_px: r_dist,
                best_px: q.mark_px,
                worst_px: entry,
                sl_covered_contracts: 0.05,
                sl_algo_id: "bench_algo_1".to_string(),
                partial_harvest_done: false,
                opened_at_ms: base_req.now_ms - 7_200_000,
                profile: ExitProfile::RunnerPure,
                stall_hours_limit: 16.0,
                custom_wake_above_px: None,
                custom_wake_below_px: None,
                leverage: 3,
                margin_usd: (entry * 0.05 * ACTIVE_SWAPS[0].ct_val) / 3.0,
                entry_risk_pct: PERP_DEFAULT_RISK_PCT,
                genome_id: "v10.0_MultiHorizon_Runner".to_string(),
                sl_algo_ids: vec!["bench_algo_1".to_string()],
            });
        }
    }

    // 5 warmup iterations
    for _ in 0..5 {
        let resp = engine.execute_request(base_req.clone(), Instant::now());
        let _ = serialize_scan_response(&resp);
    }

    // Timed warm scan iterations (full scan + JSON serialization)
    let mut scan_latencies_us = Vec::with_capacity(iterations);
    let t_scan_total = Instant::now();
    for _ in 0..iterations {
        let t_iter = Instant::now();
        let resp = engine.execute_request(base_req.clone(), t_iter);
        let serialized = serialize_scan_response(&resp);
        std::hint::black_box(serialized.len());
        scan_latencies_us.push(t_iter.elapsed().as_micros() as u64);
    }
    let scan_total_us = t_scan_total.elapsed().as_micros() as u64;
    scan_latencies_us.sort_unstable();
    let scan_min_us = scan_latencies_us.first().copied().unwrap_or(0);
    let scan_max_us = scan_latencies_us.last().copied().unwrap_or(0);
    let scan_p50_us = scan_latencies_us[iterations / 2];
    let scan_p99_us = scan_latencies_us[((iterations * 99) / 100).min(iterations - 1)];
    let scan_avg_us = (scan_total_us as f64) / (iterations as f64);

    // Timed warm check_order iterations
    let mut check_req = base_req.clone();
    check_req.cmd = "check_order".to_string();
    let eth_px = check_req.quotes[1].as_ref().map(|q| q.mark_px).unwrap_or(3000.0);
    check_req.order = Some(OrderCheckPayload {
        action: "OPEN".to_string(),
        inst_id: "ETH-USDT-SWAP".to_string(),
        side: "long".to_string(),
        limit_px: eth_px,
        sl_px: eth_px * 0.975,
        tp_px: Some(eth_px * 1.045),
        target_margin_usd: Some(95.0),
        risk_pct: 0.024,
        max_lever: 5,
        close_fraction: None,
        profile: Some("SWING_HYBRID".to_string()),
        is_aplus: false,
    });
    let t_check = Instant::now();
    for _ in 0..iterations {
        let resp = engine.execute_request(check_req.clone(), Instant::now());
        std::hint::black_box(resp.ok);
    }
    let check_order_avg_us = (t_check.elapsed().as_micros() as f64) / (iterations as f64);

    // 1 parallel 18-core WFO evolve run
    let (wfo_res, evolve_wall_ms) = {
        let (store_arc, incumbent) = {
            let guard = match engine.state.read() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            (Arc::clone(&guard.store), guard.genome.clone())
        };
        let t_wfo = Instant::now();
        let r = crate::wfo::run_parallel_wfo(&store_arc, &incumbent, days, challengers);
        (r, t_wfo.elapsed().as_secs_f64() * 1000.0)
    };

    let mut out = String::with_capacity(1024);
    out.push_str("{\"ok\":true,\"floorsOk\":true,\"floorsSha256\":");
    write_escaped_str(&mut out, &floors_sha256);
    out.push_str(",\"totalBarsLoaded\":");
    out.push_str(&total_bars.to_string());
    out.push_str(",\"storeLoadMs\":");
    push_f64(&mut out, store_load_ms);
    out.push_str(",\"scanIterations\":");
    out.push_str(&iterations.to_string());
    out.push_str(",\"scanAvgUs\":");
    push_f64(&mut out, scan_avg_us);
    out.push_str(",\"scanMinUs\":");
    out.push_str(&scan_min_us.to_string());
    out.push_str(",\"scanP50Us\":");
    out.push_str(&scan_p50_us.to_string());
    out.push_str(",\"scanP99Us\":");
    out.push_str(&scan_p99_us.to_string());
    out.push_str(",\"scanMaxUs\":");
    out.push_str(&scan_max_us.to_string());
    out.push_str(",\"checkOrderAvgUs\":");
    push_f64(&mut out, check_order_avg_us);
    out.push_str(",\"evolveDays\":");
    out.push_str(&days.to_string());
    out.push_str(",\"evolveChallengers\":");
    out.push_str(&wfo_res.challengers_evaluated.to_string());
    out.push_str(",\"evolveElapsedMs\":");
    push_f64(&mut out, evolve_wall_ms);
    out.push_str(",\"evolveVerdict\":");
    write_escaped_str(&mut out, &wfo_res.verdict);
    out.push_str(",\"evolveWinnerReturnPct\":");
    push_f64(&mut out, wfo_res.winner.total_return_pct);
    out.push_str(",\"evolveWinnerSharpe\":");
    push_f64(&mut out, wfo_res.winner.sharpe);
    out.push_str(",\"evolveWinnerPf\":");
    push_f64(&mut out, wfo_res.winner.profit_factor);
    out.push('}');
    println!("{}", out);
    Ok(0)
}

fn main() {
    let all_args: Vec<String> = env::args().skip(1).collect();
    if all_args.is_empty() {
        eprintln!("Error: missing subcommand.\n\n{}", usage_text());
        process::exit(EXIT_CLI_USAGE_ERR);
    }

    let subcmd = all_args[0].as_str();
    let rest = &all_args[1..];
    let root = detect_workspace_root();

    let result = match subcmd {
        "migrate-legacy" => cmd_migrate_legacy(&root, rest),
        "scan" => cmd_scan(&root, rest),
        "check-order" | "check_order" => cmd_check_order(&root, rest),
        "evolve" => cmd_evolve(&root, rest),
        "serve" => cmd_serve(&root, rest),
        "bench" => cmd_bench(&root, rest),
        "help" | "--help" | "-h" => {
            println!("{}", usage_text());
            Ok(0)
        }
        unknown => Err((
            EXIT_CLI_USAGE_ERR,
            format!("Unknown subcommand '{}'", unknown),
        )),
    };

    match result {
        Ok(0) => {}
        Ok(code) => process::exit(code),
        Err((code, msg)) => {
            eprintln!("Error: {}\n\n{}", msg, usage_text());
            process::exit(code);
        }
    }
}
