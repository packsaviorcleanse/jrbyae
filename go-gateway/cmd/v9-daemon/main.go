// free signals: https://194-242-56-10.sslip.io/m/gh
package main

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"math"
	"net"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"aether-v9/cmd/internal/gateway"
	"aether-v9/pkg/contracts"
	"aether-v9/pkg/kernelclient"
	"aether-v9/pkg/ledger"
	"aether-v9/pkg/market"
	"aether-v9/pkg/okxexec"
	"aether-v9/pkg/riskcheck"
	"aether-v9/pkg/sentinel"
	"aether-v9/pkg/web"
)

// DaemonRPCRequest is the newline-delimited JSON request over state/v9/daemon.sock.
type DaemonRPCRequest struct {
	Cmd             string   `json:"cmd"` // "ping" | "status" | "brief" | "scan" | "market_sync" | "sync" | "open" | "close" | "sl" | "profile" | "evolve" | "resume" | "wait"
	Top             int      `json:"top,omitempty"`
	All             bool     `json:"all,omitempty"`
	InstId          string   `json:"instId,omitempty"`
	Side            string   `json:"side,omitempty"`
	SlPx            float64  `json:"slPx,omitempty"`
	TpPx            *float64 `json:"tpPx,omitempty"`
	ClearTp         bool     `json:"clearTp,omitempty"`
	LimitPx         float64  `json:"limitPx,omitempty"`
	MarginUsd       float64  `json:"marginUsd,omitempty"`
	HasMargin       bool     `json:"hasMargin,omitempty"`
	RiskPct         float64  `json:"riskPct,omitempty"`
	Lever           int      `json:"lever,omitempty"`
	IsAPlus         bool     `json:"isAPlus,omitempty"`
	Profile         string   `json:"profile,omitempty"`
	StallHours      float64  `json:"stallHours,omitempty"`
	Pct             float64  `json:"pct,omitempty"`
	Reason          string   `json:"reason,omitempty"`
	Execute         bool     `json:"execute,omitempty"`
	ExecutionTarget string   `json:"executionTarget,omitempty"`
	Days            int      `json:"days,omitempty"`
	Challengers     int      `json:"challengers,omitempty"`
	Promote         bool     `json:"promote,omitempty"`
	Mode            string   `json:"mode,omitempty"`
	CutoffTsMs      int64    `json:"cutoffTsMs,omitempty"`
	ConfirmDdReset  bool     `json:"confirmDdReset,omitempty"`
	ConfirmSlReview bool     `json:"confirmSlReview,omitempty"`
	SinceSeq        int64    `json:"sinceSeq,omitempty"`
	HasSince        bool     `json:"hasSince,omitempty"`
	TimeoutSec      int      `json:"timeoutSec,omitempty"`
}

// DaemonRPCResponse is the newline-delimited JSON reply over state/v9/daemon.sock.
type DaemonRPCResponse struct {
	Ok         bool                          `json:"ok"`
	Error      string                        `json:"error,omitempty"`
	Source     string                        `json:"source,omitempty"`
	ElapsedUs  int64                         `json:"elapsedUs"`
	UptimeSec  int64                         `json:"uptimeSec,omitempty"`
	Pid        int                           `json:"pid,omitempty"`
	MemAllocMB float64                       `json:"memAllocMb,omitempty"`
	MemSysMB   float64                       `json:"memSysMb,omitempty"`
	Account    *contracts.AccountState       `json:"account,omitempty"`
	Positions  []contracts.TrackedPosition   `json:"positions,omitempty"`
	Scan       *contracts.KernelScanResponse `json:"scan,omitempty"`
	OrderPlan  *contracts.SizingPlan         `json:"orderPlan,omitempty"`
	Executed   bool                          `json:"executed"`
	DryRun     bool                          `json:"dryRun"`
	Receipt    *okxexec.OrderReceipt         `json:"receipt,omitempty"`
	AlgoId     string                        `json:"algoId,omitempty"`
	AlgoIds    []string                      `json:"algoIds,omitempty"`
	Message    string                        `json:"message,omitempty"`
	BarsSynced int                           `json:"barsSynced,omitempty"`
	Evolve     map[string]any                `json:"evolve,omitempty"`
	WakeEvents []contracts.WakeEvent         `json:"wakeEvents,omitempty"`
	LatestSeq  int64                         `json:"latestSeq,omitempty"`
	TimedOut   bool                          `json:"timedOut,omitempty"`
}

type instLotSpec struct {
	LotSz float64
	MinSz float64
}

var swapLotSpecs = map[string]instLotSpec{
	"XAU-USDT-SWAP":  {LotSz: 1.0, MinSz: 1.0},
	"XAG-USDT-SWAP":  {LotSz: 1.0, MinSz: 1.0},
	"INTC-USDT-SWAP": {LotSz: 0.1, MinSz: 0.1},
}

func roundToLotSz(instId string, rawSz float64) float64 {
	spec, ok := swapLotSpecs[instId]
	if !ok {
		spec = instLotSpec{LotSz: 0.01, MinSz: 0.01}
	}
	steps := math.Floor((rawSz + 1e-12) / spec.LotSz)
	sz := steps * spec.LotSz
	if sz < spec.MinSz {
		return spec.MinSz
	}
	return math.Round(sz*1e6) / 1e6
}

type daemonFlags struct {
	Once       bool
	JSON       bool
	ConfigPath string
	RootDir    string
	Help       bool
}

func parseDaemonFlags(args []string) (daemonFlags, error) {
	out := daemonFlags{ConfigPath: "config/v9.json"}
	for i := 0; i < len(args); i++ {
		tok := args[i]
		if !strings.HasPrefix(tok, "-") {
			return out, fmt.Errorf("unexpected positional argument %q", tok)
		}
		key := tok
		val := ""
		hasEq := false
		if eq := strings.IndexByte(tok, '='); eq >= 0 {
			key = tok[:eq]
			val = tok[eq+1:]
			hasEq = true
		}
		switch key {
		case "-h", "--help":
			out.Help = true
		case "--once":
			if hasEq {
				b, err := strconv.ParseBool(val)
				if err != nil {
					return out, fmt.Errorf("invalid boolean value for %s: %q", key, val)
				}
				out.Once = b
			} else {
				out.Once = true
			}
		case "--json":
			if hasEq {
				b, err := strconv.ParseBool(val)
				if err != nil {
					return out, fmt.Errorf("invalid boolean value for %s: %q", key, val)
				}
				out.JSON = b
			} else {
				out.JSON = true
			}
		case "--config", "--root":
			if !hasEq {
				if i+1 >= len(args) || strings.HasPrefix(args[i+1], "--") || args[i+1] == "-h" {
					return out, fmt.Errorf("flag %s requires a value", key)
				}
				i++
				val = args[i]
			}
			if strings.TrimSpace(val) == "" {
				return out, fmt.Errorf("flag %s cannot be empty", key)
			}
			if key == "--config" {
				out.ConfigPath = val
			} else {
				out.RootDir = val
			}
		default:
			return out, fmt.Errorf("unknown flag %q", key)
		}
	}
	return out, nil
}

func printDaemonUsage(w io.Writer) {
	fmt.Fprintln(w, "Usage: v9-daemon [--once] [--json] [--config config/v9.json] [--root <dir>]")
}

func resolveRootDir(explicitRoot, cfgHint string) (string, error) {
	if explicitRoot != "" {
		return filepath.Abs(explicitRoot)
	}
	if filepath.IsAbs(cfgHint) {
		if _, err := os.Stat(cfgHint); err == nil {
			return filepath.Dir(filepath.Dir(cfgHint)), nil
		}
	}
	var candidates []string
	if cwd, err := os.Getwd(); err == nil {
		candidates = append(candidates, cwd, filepath.Dir(cwd))
	}
	if exe, err := os.Executable(); err == nil {
		if realExe, err := filepath.EvalSymlinks(exe); err == nil {
			exe = realExe
		}
		exeDir := filepath.Dir(exe)
		candidates = append(candidates, filepath.Dir(exeDir), exeDir)
	}
	for _, c := range candidates {
		p := cfgHint
		if !filepath.IsAbs(p) {
			p = filepath.Join(c, cfgHint)
		}
		if st, err := os.Stat(p); err == nil && !st.IsDir() {
			return filepath.Abs(c)
		}
	}
	return os.Getwd()
}

func resolvePath(rootDir, p string) string {
	if filepath.IsAbs(p) {
		return p
	}
	return filepath.Join(rootDir, p)
}

func loadConfig(rootDir, cfgPath string) (contracts.V9Config, error) {
	cfg, err := gateway.ReadConfig(rootDir, cfgPath)
	if err != nil {
		return cfg, err
	}
	if cfg.Trading.DefaultLeverage <= 0 {
		cfg.Trading.DefaultLeverage = 5
	}
	if cfg.Trading.TargetMarginUsd <= 0 {
		cfg.Trading.TargetMarginUsd = 95.0
	}
	if cfg.Trading.DefaultRiskPct <= 0 {
		cfg.Trading.DefaultRiskPct = contracts.PerpDefaultRiskPct
	}
	if cfg.Trading.DefaultExitProfile == "" {
		cfg.Trading.DefaultExitProfile = "RUNNER_PURE"
	}
	if cfg.Trading.WakeReadinessThreshold <= 0 {
		cfg.Trading.WakeReadinessThreshold = 68.0
	}
	if cfg.Autonomous.UsOpenEntryScanIntervalSec <= 0 {
		cfg.Autonomous.UsOpenEntryScanIntervalSec = 60
	}
	if cfg.Autonomous.OffHoursEntryScanIntervalSec <= 0 {
		cfg.Autonomous.OffHoursEntryScanIntervalSec = 3600
	}
	if cfg.Autonomous.AnomalyMove15mPct <= 0 {
		cfg.Autonomous.AnomalyMove15mPct = 1.8
	}
	if cfg.Autonomous.AnomalyAtr1hMult <= 0 {
		cfg.Autonomous.AnomalyAtr1hMult = 1.5
	}
	if cfg.Autonomous.AnomalyL2Imbalance <= 0 {
		cfg.Autonomous.AnomalyL2Imbalance = 0.72
	}
	if cfg.Autonomous.SentinelIntervalMs <= 0 {
		cfg.Autonomous.SentinelIntervalMs = 1000
	}
	if cfg.Autonomous.MarketTickIntervalMs <= 0 {
		cfg.Autonomous.MarketTickIntervalMs = 2000
	}
	if cfg.Autonomous.AccountSyncIntervalMs <= 0 {
		cfg.Autonomous.AccountSyncIntervalMs = 10000
	}
	if cfg.Autonomous.CandleSyncIntervalMs <= 0 {
		cfg.Autonomous.CandleSyncIntervalMs = 60000
	}
	if cfg.Paths.BarsDir == "" {
		cfg.Paths.BarsDir = "data/v9/bars"
	}
	if cfg.Paths.ManifestPath == "" {
		cfg.Paths.ManifestPath = "data/v9/manifest.json"
	}
	if cfg.Paths.LegacyCandlesDir == "" {
		cfg.Paths.LegacyCandlesDir = "data/candles"
	}
	if cfg.Paths.StateDir == "" {
		cfg.Paths.StateDir = "state/v9"
	}
	if cfg.Paths.LegacyStateDir == "" {
		cfg.Paths.LegacyStateDir = "state"
	}
	if cfg.Paths.PositionsPath == "" {
		cfg.Paths.PositionsPath = "state/v9/positions.json"
	}
	if cfg.Paths.LastScanPath == "" {
		cfg.Paths.LastScanPath = "state/v9/last_scan.json"
	}
	if cfg.Paths.OrderIntentsPath == "" {
		cfg.Paths.OrderIntentsPath = "state/order_intents.json"
	}
	if cfg.Paths.ImmutableFloorsPath == "" {
		cfg.Paths.ImmutableFloorsPath = "scripts/immutable_floors.mjs"
	}
	if cfg.Paths.WakeQueuePath == "" {
		cfg.Paths.WakeQueuePath = "state/v9/wake_events.jsonl"
	}
	if cfg.Paths.KernelSocketPath == "" {
		cfg.Paths.KernelSocketPath = "state/v9/kernel.sock"
	}
	if cfg.Paths.DaemonSocketPath == "" {
		cfg.Paths.DaemonSocketPath = "state/v9/daemon.sock"
	}
	if cfg.Web.ListenAddr == "" {
		cfg.Web.ListenAddr = "127.0.0.1:3888"
	}
	if cfg.Web.DashboardDir == "" {
		cfg.Web.DashboardDir = "dashboard"
	}
	return cfg, nil
}

func isProcessAlive(pid int) bool {
	if pid <= 0 {
		return false
	}
	err := syscall.Kill(pid, 0)
	return err == nil || errors.Is(err, syscall.EPERM)
}

func acquirePidFile(pidPath string) (func(), error) {
	if err := os.MkdirAll(filepath.Dir(pidPath), 0o755); err != nil {
		return nil, fmt.Errorf("mkdir pid dir: %w", err)
	}
	if raw, err := os.ReadFile(pidPath); err == nil {
		if oldPid, pErr := strconv.Atoi(strings.TrimSpace(string(raw))); pErr == nil {
			if oldPid > 0 && oldPid != os.Getpid() && isProcessAlive(oldPid) {
				return nil, fmt.Errorf("v9-daemon already running (pid=%d, pidFile=%s)", oldPid, pidPath)
			}
		}
	}
	myPid := os.Getpid()
	tmpPath := fmt.Sprintf("%s.%d.tmp", pidPath, myPid)
	if err := os.WriteFile(tmpPath, []byte(fmt.Sprintf("%d\n", myPid)), 0o644); err != nil {
		return nil, fmt.Errorf("write pid tmp: %w", err)
	}
	if err := os.Rename(tmpPath, pidPath); err != nil {
		_ = os.Remove(tmpPath)
		return nil, fmt.Errorf("rename pid file: %w", err)
	}
	cleanup := func() {
		if raw, err := os.ReadFile(pidPath); err == nil {
			if curPid, pErr := strconv.Atoi(strings.TrimSpace(string(raw))); pErr == nil && curPid == myPid {
				_ = os.Remove(pidPath)
			}
		}
	}
	return cleanup, nil
}

func ensureBinaryBars(ctx context.Context, rootDir string, cfg *contracts.V9Config) error {
	barsDir := resolvePath(rootDir, cfg.Paths.BarsDir)
	if err := os.MkdirAll(barsDir, 0o755); err != nil {
		return fmt.Errorf("mkdir barsDir: %w", err)
	}
	entries, err := os.ReadDir(barsDir)
	if err == nil {
		binCount := 0
		for _, e := range entries {
			if !e.IsDir() && strings.HasSuffix(e.Name(), ".bin") {
				if info, iErr := e.Info(); iErr == nil && info.Size() >= contracts.BarHeaderBytes {
					binCount++
				}
			}
		}
		if binCount > 0 {
			return nil
		}
	}

	kernelBin := filepath.Join(rootDir, "bin", "v9-kernel")
	if st, err := os.Stat(kernelBin); err != nil || st.IsDir() {
		log.Printf("[v9-daemon] bars dir %s is empty and %s not found; skipping migrate-legacy", barsDir, kernelBin)
		return nil
	}

	legacyDir := resolvePath(rootDir, cfg.Paths.LegacyCandlesDir)
	manifestPath := resolvePath(rootDir, cfg.Paths.ManifestPath)

	migCtx, cancel := context.WithTimeout(ctx, 20*time.Second)
	defer cancel()

	log.Printf("[v9-daemon] data/v9/bars is empty -> running %s migrate-legacy ...", kernelBin)
	cmd := exec.CommandContext(migCtx, kernelBin,
		"migrate-legacy",
		"--legacy-dir", legacyDir,
		"--bars-dir", barsDir,
		"--manifest", manifestPath,
	)
	cmd.Dir = rootDir
	out, err := cmd.CombinedOutput()
	if err != nil {
		// Fallback to default flags in case kernel binary uses --out-dir or defaults
		fallbackCtx, fbCancel := context.WithTimeout(ctx, 20*time.Second)
		defer fbCancel()
		fbCmd := exec.CommandContext(fallbackCtx, kernelBin, "migrate-legacy")
		fbCmd.Dir = rootDir
		fbOut, fbErr := fbCmd.CombinedOutput()
		if fbErr != nil {
			return fmt.Errorf("v9-kernel migrate-legacy failed: %v (%s / %s)", err, strings.TrimSpace(string(out)), strings.TrimSpace(string(fbOut)))
		}
		out = fbOut
	}
	log.Printf("[v9-daemon] migrate-legacy complete: %s", strings.TrimSpace(string(out)))
	return nil
}

func normalizeInstId(raw string) string {
	s := strings.ToUpper(strings.TrimSpace(raw))
	for _, sym := range contracts.ActiveSwaps24 {
		if s == sym || s+"-USDT-SWAP" == sym {
			return sym
		}
	}
	return s
}

func defaultStallHours(profile string) float64 {
	switch strings.ToUpper(profile) {
	case "SCALP_TARGET":
		return 6.0
	case "RUNNER_PURE":
		return 24.0
	default:
		return 12.0
	}
}

func fileExists(path string) bool {
	st, err := os.Stat(path)
	return err == nil && !st.IsDir()
}

type daemonServer struct {
	rootDir   string
	cfg       *contracts.V9Config
	feed      *market.Feed
	okx       *okxexec.Adapter
	kc        *kernelclient.Client
	led       *ledger.Manager
	pilot     *sentinel.Pilot
	startedAt time.Time
	opMu      sync.Mutex
	wg        sync.WaitGroup
}

func (d *daemonServer) refreshSentinelFlags(acct *contracts.AccountState) {
	if d.led != nil {
		d.led.RefreshSentinelFlags(acct)
		return
	}
	legacyState := resolvePath(d.rootDir, d.cfg.Paths.LegacyStateDir)
	if fileExists(filepath.Join(legacyState, "KILL_SWITCH")) {
		acct.KillSwitch = true
	}
	if fileExists(filepath.Join(legacyState, "PAUSE_ENTRIES")) {
		acct.PauseEntries = true
	}
}

func (d *daemonServer) serveUDS(ctx context.Context, ln net.Listener) {
	for {
		conn, err := ln.Accept()
		if err != nil {
			if ctx.Err() != nil || errors.Is(err, net.ErrClosed) {
				return
			}
			log.Printf("[daemon-uds] accept error: %v", err)
			continue
		}
		d.wg.Add(1)
		go func(c net.Conn) {
			defer d.wg.Done()
			d.handleConn(ctx, c)
		}(conn)
	}
}

func (d *daemonServer) handleConn(parentCtx context.Context, conn net.Conn) {
	defer conn.Close()
	start := time.Now()
	_ = conn.SetReadDeadline(start.Add(5 * time.Second))

	reader := bufio.NewReaderSize(conn, 64*1024)
	line, err := reader.ReadBytes('\n')
	if err != nil && !errors.Is(err, io.EOF) {
		d.writeResp(conn, DaemonRPCResponse{Ok: false, Source: "daemon_uds", Error: fmt.Sprintf("read rpc request: %v", err)})
		return
	}
	line = []byte(strings.TrimSpace(string(line)))
	if len(line) == 0 {
		d.writeResp(conn, DaemonRPCResponse{Ok: false, Source: "daemon_uds", Error: "empty rpc request"})
		return
	}
	_ = conn.SetReadDeadline(time.Time{})

	var req DaemonRPCRequest
	if err := json.Unmarshal(line, &req); err != nil {
		d.writeResp(conn, DaemonRPCResponse{Ok: false, Source: "daemon_uds", Error: fmt.Sprintf("invalid rpc json: %v", err)})
		return
	}

	timeout := 5 * time.Second
	switch req.Cmd {
	case gateway.MarketSyncRPC, "sync", "open", "close", "sl", "execute_open", "execute_close", "execute_sl", "resume":
		timeout = 25 * time.Second
	case "evolve":
		timeout = 65 * time.Second
	case "wait":
		tSec := req.TimeoutSec
		if tSec <= 0 {
			tSec = 3600
		}
		if tSec > 86400 {
			tSec = 86400
		}
		timeout = time.Duration(tSec+5) * time.Second
	}

	rpcCtx, cancel := context.WithTimeout(parentCtx, timeout)
	defer cancel()

	resp := d.dispatch(rpcCtx, req)
	resp.Source = "daemon_uds"
	resp.Pid = os.Getpid()
	resp.UptimeSec = int64(time.Since(d.startedAt).Seconds())
	resp.ElapsedUs = time.Since(start).Microseconds()
	d.writeResp(conn, resp)
}

func (d *daemonServer) writeResp(conn net.Conn, resp DaemonRPCResponse) {
	_ = conn.SetWriteDeadline(time.Now().Add(5 * time.Second))
	raw, err := json.Marshal(resp)
	if err != nil {
		raw = []byte(`{"ok":false,"source":"daemon_uds","error":"marshal response failed"}`)
	}
	raw = append(raw, '\n')
	_, _ = conn.Write(raw)
}

func (d *daemonServer) buildScanRequest(acct contracts.AccountState, positions []contracts.TrackedPosition, snap contracts.LiveMarketFile) contracts.KernelScanRequest {
	d.refreshSentinelFlags(&acct)
	quotes := snap.Quotes
	if quotes == nil {
		quotes = map[string]contracts.LiveQuote{}
	}
	return contracts.KernelScanRequest{
		Cmd:                  "scan",
		NowMs:                time.Now().UnixMilli(),
		AllowExtendedHoursUs: d.cfg.Trading.AllowExtendedHoursUs,
		TargetMarginUsd:      d.cfg.Trading.TargetMarginUsd,
		DefaultRiskPct:       d.cfg.Trading.DefaultRiskPct,
		Account:              acct,
		Positions:            positions,
		Quotes:               quotes,
		Intel:                snap.Intel,
	}
}

func (d *daemonServer) dispatch(ctx context.Context, req DaemonRPCRequest) DaemonRPCResponse {
	if req.Execute {
		switch req.Cmd {
		case "execute_open", "execute_close", "execute_sl":
			if req.ExecutionTarget == "" || req.ExecutionTarget != gateway.ExecutionTarget(d.cfg) {
				return DaemonRPCResponse{Error: "EXECUTION_TARGET_MISMATCH: check mode and account, then restart the daemon"}
			}
			req.Cmd = strings.TrimPrefix(req.Cmd, "execute_")
		default:
			return DaemonRPCResponse{Error: "EXECUTION_TARGET_REQUIRED: use the matching v9 CLI version"}
		}
	}
	switch req.Cmd {
	case "ping":
		return DaemonRPCResponse{Ok: true, Message: "pong"}

	case "status", "brief":
		var ms runtime.MemStats
		runtime.ReadMemStats(&ms)
		scanResp, acct, positions := d.pilot.LatestScan()
		d.refreshSentinelFlags(&acct)
		if scanResp == nil {
			sCtx, cancel := context.WithTimeout(ctx, 2*time.Second)
			scanResp, _ = d.kc.Scan(sCtx, d.buildScanRequest(acct, positions, d.feed.Snapshot()))
			cancel()
		}
		_, latestSeq, _ := d.led.ReadWakeEventsSince(0)
		return DaemonRPCResponse{
			Ok:         true,
			MemAllocMB: float64(ms.Alloc) / (1024.0 * 1024.0),
			MemSysMB:   float64(ms.Sys) / (1024.0 * 1024.0),
			Account:    &acct,
			Positions:  positions,
			Scan:       scanResp,
			LatestSeq:  latestSeq,
		}

	case "scan":
		cachedScan, acct, positions := d.pilot.LatestScan()
		snap := d.feed.Snapshot()
		sCtx, cancel := context.WithTimeout(ctx, 2*time.Second)
		freshScan, err := d.kc.Scan(sCtx, d.buildScanRequest(acct, positions, snap))
		cancel()
		if err != nil {
			if cachedScan != nil {
				return DaemonRPCResponse{Ok: true, Account: &acct, Positions: positions, Scan: cachedScan}
			}
			return DaemonRPCResponse{Ok: false, Error: err.Error()}
		}
		return DaemonRPCResponse{Ok: true, Account: &acct, Positions: positions, Scan: freshScan}

	case gateway.MarketSyncRPC, "sync":
		// Also protect clients using the legacy RPC name. Scheduled trading and
		// daemon --once run independently of operator market refreshes.
		bars, err := gateway.SyncMarket(ctx, d.feed, isOfflineSimFeed(d.cfg), d.kc.ReloadBars)
		if err != nil {
			return DaemonRPCResponse{Ok: false, BarsSynced: bars, Error: err.Error()}
		}
		return DaemonRPCResponse{Ok: true, BarsSynced: bars, Message: "MARKET_SYNC_OK"}

	case "open":
		return d.handleOpen(ctx, req)

	case "close":
		return d.handleClose(ctx, req)

	case "sl":
		return d.handleSl(ctx, req)

	case "profile":
		return d.handleProfile(ctx, req)

	case "evolve":
		days := req.Days
		if days <= 0 {
			days = 180
		}
		challengers := req.Challengers
		if challengers <= 0 {
			challengers = 64
		}
		res, err := d.kc.RunEvolveWithOpts(ctx, kernelclient.EvolveOptions{
			Days:        days,
			Challengers: challengers,
			Promote:     req.Promote,
			Mode:        req.Mode,
			CutoffTsMs:  req.CutoffTsMs,
		})
		if err != nil {
			return DaemonRPCResponse{Ok: false, Error: err.Error()}
		}
		return DaemonRPCResponse{Ok: true, Evolve: res}

	case "resume":
		return d.handleResume(ctx, req)

	case "wait":
		return d.handleWait(ctx, req)

	default:
		return DaemonRPCResponse{Ok: false, Error: fmt.Sprintf("unknown daemon rpc cmd %q", req.Cmd)}
	}
}

func (d *daemonServer) handleOpen(ctx context.Context, req DaemonRPCRequest) DaemonRPCResponse {
	if req.Execute {
		d.opMu.Lock()
		defer d.opMu.Unlock()
	}

	instId := normalizeInstId(req.InstId)
	side := strings.ToLower(strings.TrimSpace(req.Side))
	if instId == "" || (side != "long" && side != "short") || req.SlPx <= 0 {
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: "invalid open parameters (require instId, side=long|short, slPx>0)"}
	}

	marginUsd := d.cfg.Trading.TargetMarginUsd
	if req.HasMargin {
		marginUsd = req.MarginUsd
	}
	riskPct := req.RiskPct
	if riskPct <= 0 {
		riskPct = d.cfg.Trading.DefaultRiskPct
	}
	lever := req.Lever
	if lever <= 0 {
		lever = d.cfg.Trading.DefaultLeverage
	}
	profile := strings.ToUpper(strings.TrimSpace(req.Profile))
	if profile == "" {
		profile = d.cfg.Trading.DefaultExitProfile
	}

	snap := d.feed.Snapshot()
	quotes := make(map[string]contracts.LiveQuote, len(snap.Quotes)+1)
	for k, v := range snap.Quotes {
		quotes[k] = v
	}

	// Fetch live L2 orderbook for accurate spread & slippage floor checks.
	bookCtx, bookCancel := context.WithTimeout(ctx, 5*time.Second)
	liveQuote, bookErr := d.okx.FetchOrderBook(bookCtx, instId, 5)
	bookCancel()
	if bookErr != nil {
		if req.Execute {
			return DaemonRPCResponse{Ok: false, DryRun: false, Error: fmt.Sprintf("LIVE_BOOK_REQUIRED: %v", bookErr)}
		}
	} else {
		if prev, ok := quotes[instId]; ok {
			if liveQuote.MarkPx <= 0 {
				liveQuote.MarkPx = prev.MarkPx
			}
			if liveQuote.LastPx <= 0 {
				liveQuote.LastPx = prev.LastPx
			}
			if liveQuote.Open24h <= 0 {
				liveQuote.Open24h = prev.Open24h
			}
			if liveQuote.FundingRate == 0 {
				liveQuote.FundingRate = prev.FundingRate
			}
		}
		if liveQuote.MarkPx <= 0 && liveQuote.Bid1 > 0 && liveQuote.Ask1 > 0 {
			liveQuote.MarkPx = 0.5 * (liveQuote.Bid1 + liveQuote.Ask1)
		}
		liveQuote.InstId = instId
		quotes[instId] = liveQuote
	}

	_, acct, positions := d.pilot.LatestScan()
	if req.Execute || acct.TotalEqUsd <= 0 {
		bCtx, bCancel := context.WithTimeout(ctx, 10*time.Second)
		bundle, bErr := d.okx.FetchAccountBundle(bCtx)
		bCancel()
		if bErr != nil {
			if req.Execute {
				return DaemonRPCResponse{Ok: false, DryRun: false, Error: fmt.Sprintf("ACCOUNT_SYNC_FAILED: %v", bErr)}
			}
		} else {
			recAcct, recPos, wakes, rErr := d.led.Reconcile(bundle, quotes)
			if rErr == nil {
				acct = recAcct
				positions = recPos
				if len(wakes) > 0 {
					_ = d.led.AppendWakeEvents(wakes)
				}
			} else if req.Execute {
				return DaemonRPCResponse{Ok: false, DryRun: false, Error: fmt.Sprintf("LEDGER_RECONCILE_FAILED: %v", rErr)}
			}
		}
	}
	d.refreshSentinelFlags(&acct)

	checkReq := contracts.KernelScanRequest{
		Cmd:                  "check_order",
		NowMs:                time.Now().UnixMilli(),
		AllowExtendedHoursUs: d.cfg.Trading.AllowExtendedHoursUs,
		TargetMarginUsd:      marginUsd,
		DefaultRiskPct:       riskPct,
		Account:              acct,
		Positions:            positions,
		Quotes:               quotes,
		Intel:                snap.Intel,
		Order: &contracts.OrderCheckPayload{
			Action:          "OPEN",
			InstId:          instId,
			Side:            side,
			LimitPx:         req.LimitPx,
			SlPx:            req.SlPx,
			TpPx:            req.TpPx,
			TargetMarginUsd: marginUsd,
			RiskPct:         riskPct,
			MaxLever:        lever,
			IsAPlus:         req.IsAPlus,
			Profile:         profile,
		},
	}

	cCtx, cCancel := context.WithTimeout(ctx, 3*time.Second)
	checkResp, err := d.kc.CheckOrder(cCtx, checkReq)
	cCancel()
	if err != nil {
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: fmt.Sprintf("KERNEL_CHECK_ORDER_FAILED: %v", err)}
	}
	if !checkResp.Ok || !checkResp.FloorsOk || checkResp.FloorsSha256 != contracts.ExpectedFloorsSha256 {
		msg := checkResp.Error
		if msg == "" {
			msg = "IMMUTABLE_FLOORS_VERIFICATION_FAILED"
		}
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Scan: checkResp, Error: msg}
	}
	if checkResp.OrderPlan == nil {
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Scan: checkResp, Error: "KERNEL_RETURNED_NIL_ORDER_PLAN"}
	}
	plan := checkResp.OrderPlan
	if !plan.Allowed {
		return DaemonRPCResponse{
			Ok:        false,
			DryRun:    !req.Execute,
			Executed:  false,
			Account:   &acct,
			OrderPlan: plan,
			Scan:      checkResp,
			Error:     fmt.Sprintf("%s: %s", plan.BlockCode, plan.BlockReason),
		}
	}

	// Gate 2: Mandatory Go independent riskcheck.PreCheckOrder verification.
	preRes := riskcheck.PreCheckOrder(riskcheck.PreCheckRequest{
		Account:    acct,
		Positions:  positions,
		Quote:      quotes[instId],
		Order:      *checkReq.Order,
		KernelPlan: plan,
		FloorsPath: resolvePath(d.rootDir, d.cfg.Paths.ImmutableFloorsPath),
	})
	if !preRes.Allowed {
		return DaemonRPCResponse{
			Ok:        false,
			DryRun:    !req.Execute,
			Executed:  false,
			Account:   &acct,
			OrderPlan: &preRes.Plan,
			Scan:      checkResp,
			Error:     fmt.Sprintf("%s: %s", preRes.BlockCode, preRes.BlockReason),
		}
	}
	verifiedPlan := preRes.Plan
	plan = &verifiedPlan

	if !req.Execute {
		return DaemonRPCResponse{
			Ok:        true,
			DryRun:    true,
			Executed:  false,
			Account:   &acct,
			OrderPlan: plan,
			Message:   "DRY_RUN_VALIDATED (pass --execute to submit order)",
		}
	}

	if acct.KillSwitch {
		return DaemonRPCResponse{Ok: false, DryRun: false, OrderPlan: plan, Error: "KILL_SWITCH_ACTIVE"}
	}
	if acct.Dd20FlattenPaused {
		return DaemonRPCResponse{Ok: false, DryRun: false, OrderPlan: plan, Error: "DD_20PCT_FLATTEN_AND_PAUSE: run v9 resume --confirm-dd-reset"}
	}
	if acct.SlStreakPaused {
		return DaemonRPCResponse{Ok: false, DryRun: false, OrderPlan: plan, Error: "STOPLOSS_STREAK_36H_PAUSED: run v9 resume --confirm-sl-review"}
	}
	if acct.PauseEntries {
		return DaemonRPCResponse{Ok: false, DryRun: false, OrderPlan: plan, Error: "PAUSE_ENTRIES_ACTIVE"}
	}

	nowMs := time.Now().UnixMilli()
	genomeId := strings.TrimSpace(checkResp.ActiveGenomeId)
	if genomeId == "" {
		genomeId = "v10-active"
	}
	clOrdId := fmt.Sprintf("v10o%d", time.Now().UnixNano()/1e6)
	okxOpenSide := "buy"
	if side == "short" {
		okxOpenSide = "sell"
	}
	_ = d.led.RecordOrderIntent(ledger.OrderIntentRecord{
		ClOrdId:         clOrdId,
		InstId:          instId,
		Sleeve:          "PERP",
		Side:            okxOpenSide,
		PosSide:         side,
		OrdType:         "limit",
		IntentClass:     "RISK_INCREASING",
		Action:          "OPEN_PERP",
		Status:          "SUBMITTED",
		TargetContracts: plan.Contracts,
		LimitTick:       plan.LimitPx,
		StopTick:        plan.SlPx,
		StopDistPx:      math.Abs(plan.LimitPx - plan.SlPx),
		StopDistPct:     plan.StopDistPct,
		RiskPct:         plan.RiskPct,
		Leverage:        plan.Leverage,
		MarginUsd:       plan.MarginUsd,
		MaxRiskUsd:      plan.RiskUsd,
		GenomeId:        genomeId,
		Generation:      checkResp.ActiveGeneration,
		EntryReason:     req.Reason,
		CreatedAtMs:     nowMs,
		UpdatedAtMs:     nowMs,
	})

	execCtx, execCancel := context.WithTimeout(okxexec.WithInstId(ctx, instId), 15*time.Second)
	receipt, err := d.okx.OpenPositionForInst(execCtx, instId, *plan, side, clOrdId)
	execCancel()
	if err != nil {
		_ = d.led.RecordOrderIntent(ledger.OrderIntentRecord{
			ClOrdId:     clOrdId,
			InstId:      instId,
			Sleeve:      "PERP",
			Side:        okxOpenSide,
			PosSide:     side,
			IntentClass: "RISK_INCREASING",
			Action:      "OPEN_PERP",
			Status:      "FAILED",
			GenomeId:    genomeId,
			LastError:   err.Error(),
			UpdatedAtMs: time.Now().UnixMilli(),
		})
		return DaemonRPCResponse{Ok: false, DryRun: false, Executed: false, OrderPlan: plan, Error: fmt.Sprintf("OPEN_EXEC_FAILED: %v", err)}
	}

	entryPx := receipt.FillPx
	if entryPx <= 0 {
		entryPx = plan.LimitPx
	}
	qty := receipt.FillSz
	if qty <= 0 {
		qty = plan.Contracts
	}
	initRiskDist := math.Abs(entryPx - plan.SlPx)
	stopDistPct := plan.StopDistPct
	if stopDistPct <= 0 && entryPx > 0 {
		stopDistPct = initRiskDist / entryPx
	}
	algoIds := receipt.AlgoIds
	if len(algoIds) == 0 && receipt.AlgoId != "" {
		algoIds = []string{receipt.AlgoId}
	}
	slCov := 0.0
	if len(algoIds) > 0 {
		slCov = qty
	}
	tracked := contracts.TrackedPosition{
		InstId:             instId,
		Side:               side,
		Contracts:          qty,
		EntryPx:            entryPx,
		MarkPx:             entryPx,
		MarginUsd:          plan.MarginUsd,
		Leverage:           plan.Leverage,
		EntryRiskPct:       plan.RiskPct,
		StopDistPct:        stopDistPct,
		LiqPx:              plan.LiqPx,
		CurrentSlPx:        plan.SlPx,
		CurrentTpPx:        plan.TpPx,
		InitialRiskDistPx:  initRiskDist,
		BestPx:             entryPx,
		WorstPx:            entryPx,
		SlCoveredContracts: slCov,
		SlAlgoId:           receipt.AlgoId,
		SlAlgoIds:          algoIds,
		OpenedAtMs:         time.Now().UnixMilli(),
		Profile:            profile,
		GenomeId:           genomeId,
		Generation:         checkResp.ActiveGeneration,
		IsAPlus:            req.IsAPlus,
		StallHoursLimit:    defaultStallHours(profile),
		EntryReason:        req.Reason,
	}
	recClOrdId := receipt.ClOrdId
	if recClOrdId == "" {
		recClOrdId = clOrdId
	}
	if regErr := d.led.RegisterOpenedPosition(tracked, recClOrdId, receipt.OrdId); regErr != nil {
		log.Printf("[v9-daemon] warning: RegisterOpenedPosition(%s): %v", instId, regErr)
	}

	stepCtx, stepCancel := context.WithTimeout(context.Background(), 10*time.Second)
	_, _ = d.pilot.StepOnce(stepCtx, true)
	stepCancel()

	return DaemonRPCResponse{
		Ok:        true,
		DryRun:    false,
		Executed:  true,
		Account:   &acct,
		OrderPlan: plan,
		Receipt:   receipt,
		AlgoId:    receipt.AlgoId,
		AlgoIds:   algoIds,
		Message:   "ORDER_EXECUTED_AND_REGISTERED",
	}
}

func (d *daemonServer) handleClose(ctx context.Context, req DaemonRPCRequest) DaemonRPCResponse {
	if req.Execute {
		d.opMu.Lock()
		defer d.opMu.Unlock()
	}

	instId := normalizeInstId(req.InstId)
	pct := req.Pct
	if pct <= 0 {
		pct = 100.0
	}
	if pct > 100.0 {
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: "pct must be in (0, 100]"}
	}
	if pct < 99.999 {
		return DaemonRPCResponse{
			Ok:     false,
			DryRun: !req.Execute,
			Error:  "PARTIAL_CLOSE_PROHIBITED: V10 forbids partial profit-taking (--pct must be 100)",
		}
	}
	closeFrac := 1.0

	snap := d.feed.Snapshot()
	_, acct, positions := d.pilot.LatestScan()
	if req.Execute || len(positions) == 0 {
		bCtx, bCancel := context.WithTimeout(ctx, 10*time.Second)
		bundle, bErr := d.okx.FetchAccountBundle(bCtx)
		bCancel()
		if bErr != nil {
			if req.Execute {
				return DaemonRPCResponse{Ok: false, DryRun: false, Error: fmt.Sprintf("ACCOUNT_SYNC_FAILED: %v", bErr)}
			}
		} else {
			recAcct, recPos, wakes, rErr := d.led.Reconcile(bundle, snap.Quotes)
			if rErr == nil {
				acct = recAcct
				positions = recPos
				if len(wakes) > 0 {
					_ = d.led.AppendWakeEvents(wakes)
				}
			}
		}
	}
	d.refreshSentinelFlags(&acct)
	if acct.KillSwitch {
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: "KILL_SWITCH_ACTIVE"}
	}

	var targetPos *contracts.TrackedPosition
	for i := range positions {
		if positions[i].InstId == instId && positions[i].Contracts > 0 {
			targetPos = &positions[i]
			break
		}
	}
	if targetPos == nil {
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: fmt.Sprintf("NO_OPEN_POSITION: %s", instId)}
	}

	action := "CLOSE"
	if closeFrac < 0.999 {
		action = "REDUCE"
	}
	checkReq := contracts.KernelScanRequest{
		Cmd:                  "check_order",
		NowMs:                time.Now().UnixMilli(),
		AllowExtendedHoursUs: d.cfg.Trading.AllowExtendedHoursUs,
		TargetMarginUsd:      d.cfg.Trading.TargetMarginUsd,
		DefaultRiskPct:       d.cfg.Trading.DefaultRiskPct,
		Account:              acct,
		Positions:            positions,
		Quotes:               snap.Quotes,
		Intel:                snap.Intel,
		Order: &contracts.OrderCheckPayload{
			Action:        action,
			InstId:        instId,
			Side:          targetPos.Side,
			CloseFraction: closeFrac,
		},
	}
	cCtx, cCancel := context.WithTimeout(ctx, 3*time.Second)
	checkResp, err := d.kc.CheckOrder(cCtx, checkReq)
	cCancel()
	if err != nil {
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: fmt.Sprintf("KERNEL_CHECK_ORDER_FAILED: %v", err)}
	}
	if !checkResp.Ok || !checkResp.FloorsOk || checkResp.FloorsSha256 != contracts.ExpectedFloorsSha256 {
		msg := checkResp.Error
		if msg == "" {
			msg = "IMMUTABLE_FLOORS_VERIFICATION_FAILED"
		}
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: msg}
	}
	if checkResp.OrderPlan != nil && !checkResp.OrderPlan.Allowed {
		return DaemonRPCResponse{
			Ok:        false,
			DryRun:    !req.Execute,
			OrderPlan: checkResp.OrderPlan,
			Error:     fmt.Sprintf("%s: %s", checkResp.OrderPlan.BlockCode, checkResp.OrderPlan.BlockReason),
		}
	}

	preRes := riskcheck.PreCheckOrder(riskcheck.PreCheckRequest{
		Account:    acct,
		Positions:  positions,
		Quote:      snap.Quotes[instId],
		Order:      *checkReq.Order,
		KernelPlan: checkResp.OrderPlan,
		FloorsPath: resolvePath(d.rootDir, d.cfg.Paths.ImmutableFloorsPath),
	})
	if !preRes.Allowed {
		return DaemonRPCResponse{
			Ok:        false,
			DryRun:    !req.Execute,
			OrderPlan: &preRes.Plan,
			Error:     fmt.Sprintf("%s: %s", preRes.BlockCode, preRes.BlockReason),
		}
	}

	closeSz := targetPos.Contracts
	if !req.Execute {
		return DaemonRPCResponse{
			Ok:        true,
			DryRun:    true,
			Executed:  false,
			OrderPlan: checkResp.OrderPlan,
			Message:   fmt.Sprintf("DRY_RUN_%s %s %s qty=%.6g (%.1f%%)", action, instId, targetPos.Side, closeSz, pct),
		}
	}

	exitReason := strings.TrimSpace(req.Reason)
	if exitReason == "" {
		exitReason = "MANUAL_CLI_FULL_CLOSE"
	}
	d.led.RecordPendingExitReason(instId, exitReason, "")

	execCtx, execCancel := context.WithTimeout(ctx, 15*time.Second)
	receipt, err := d.okx.CloseOrReducePosition(execCtx, instId, targetPos.Side, closeSz)
	execCancel()
	if err != nil {
		return DaemonRPCResponse{Ok: false, DryRun: false, Error: fmt.Sprintf("CLOSE_EXEC_FAILED: %v", err)}
	}

	stepCtx, stepCancel := context.WithTimeout(context.Background(), 10*time.Second)
	_, _ = d.pilot.StepOnce(stepCtx, true)
	stepCancel()

	return DaemonRPCResponse{
		Ok:       true,
		DryRun:   false,
		Executed: true,
		Receipt:  receipt,
		Message:  fmt.Sprintf("%s_EXECUTED %s qty=%.6g", action, instId, closeSz),
	}
}

func (d *daemonServer) handleSl(ctx context.Context, req DaemonRPCRequest) DaemonRPCResponse {
	if req.Execute {
		d.opMu.Lock()
		defer d.opMu.Unlock()
	}

	instId := normalizeInstId(req.InstId)
	if instId == "" || req.SlPx <= 0 {
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: "require instId and slPx > 0"}
	}

	snap := d.feed.Snapshot()
	_, acct, positions := d.pilot.LatestScan()
	if req.Execute || len(positions) == 0 {
		bCtx, bCancel := context.WithTimeout(ctx, 10*time.Second)
		bundle, bErr := d.okx.FetchAccountBundle(bCtx)
		bCancel()
		if bErr != nil {
			if req.Execute {
				return DaemonRPCResponse{Ok: false, DryRun: false, Error: fmt.Sprintf("ACCOUNT_SYNC_FAILED: %v", bErr)}
			}
		} else {
			recAcct, recPos, wakes, rErr := d.led.Reconcile(bundle, snap.Quotes)
			if rErr == nil {
				acct = recAcct
				positions = recPos
				if len(wakes) > 0 {
					_ = d.led.AppendWakeEvents(wakes)
				}
			}
		}
	}
	d.refreshSentinelFlags(&acct)
	if acct.KillSwitch {
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: "KILL_SWITCH_ACTIVE"}
	}

	var targetPos *contracts.TrackedPosition
	for i := range positions {
		if positions[i].InstId == instId && positions[i].Contracts > 0 {
			targetPos = &positions[i]
			break
		}
	}
	if targetPos == nil {
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: fmt.Sprintf("NO_OPEN_POSITION: %s", instId)}
	}

	// Strict monotonic SL check + non-immediate-trigger safety check.
	if targetPos.Side == "long" {
		if targetPos.CurrentSlPx > 0 && req.SlPx < targetPos.CurrentSlPx-1e-9 {
			return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: fmt.Sprintf("SL_RELAXATION_FORBIDDEN: new sl %.6g < current sl %.6g", req.SlPx, targetPos.CurrentSlPx)}
		}
		if targetPos.MarkPx > 0 && req.SlPx >= targetPos.MarkPx {
			return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: fmt.Sprintf("INVALID_LONG_SL: sl %.6g >= markPx %.6g", req.SlPx, targetPos.MarkPx)}
		}
	} else {
		if targetPos.CurrentSlPx > 0 && req.SlPx > targetPos.CurrentSlPx+1e-9 {
			return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: fmt.Sprintf("SL_RELAXATION_FORBIDDEN: new sl %.6g > current sl %.6g", req.SlPx, targetPos.CurrentSlPx)}
		}
		if targetPos.MarkPx > 0 && req.SlPx <= targetPos.MarkPx {
			return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: fmt.Sprintf("INVALID_SHORT_SL: sl %.6g <= markPx %.6g", req.SlPx, targetPos.MarkPx)}
		}
	}

	checkReq := contracts.KernelScanRequest{
		Cmd:                  "check_order",
		NowMs:                time.Now().UnixMilli(),
		AllowExtendedHoursUs: d.cfg.Trading.AllowExtendedHoursUs,
		TargetMarginUsd:      d.cfg.Trading.TargetMarginUsd,
		DefaultRiskPct:       d.cfg.Trading.DefaultRiskPct,
		Account:              acct,
		Positions:            positions,
		Quotes:               snap.Quotes,
		Intel:                snap.Intel,
		Order: &contracts.OrderCheckPayload{
			Action: "MOVE_SL",
			InstId: instId,
			Side:   targetPos.Side,
			SlPx:   req.SlPx,
		},
	}
	cCtx, cCancel := context.WithTimeout(ctx, 3*time.Second)
	checkResp, err := d.kc.CheckOrder(cCtx, checkReq)
	cCancel()
	if err != nil {
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: fmt.Sprintf("KERNEL_CHECK_ORDER_FAILED: %v", err)}
	}
	if !checkResp.Ok || !checkResp.FloorsOk || checkResp.FloorsSha256 != contracts.ExpectedFloorsSha256 {
		msg := checkResp.Error
		if msg == "" {
			msg = "IMMUTABLE_FLOORS_VERIFICATION_FAILED"
		}
		return DaemonRPCResponse{Ok: false, DryRun: !req.Execute, Error: msg}
	}
	if checkResp.OrderPlan != nil && !checkResp.OrderPlan.Allowed {
		return DaemonRPCResponse{
			Ok:        false,
			DryRun:    !req.Execute,
			OrderPlan: checkResp.OrderPlan,
			Error:     fmt.Sprintf("%s: %s", checkResp.OrderPlan.BlockCode, checkResp.OrderPlan.BlockReason),
		}
	}

	preRes := riskcheck.PreCheckOrder(riskcheck.PreCheckRequest{
		Account:    acct,
		Positions:  positions,
		Quote:      snap.Quotes[instId],
		Order:      *checkReq.Order,
		KernelPlan: checkResp.OrderPlan,
		FloorsPath: resolvePath(d.rootDir, d.cfg.Paths.ImmutableFloorsPath),
	})
	if !preRes.Allowed {
		return DaemonRPCResponse{
			Ok:        false,
			DryRun:    !req.Execute,
			OrderPlan: &preRes.Plan,
			Error:     fmt.Sprintf("%s: %s", preRes.BlockCode, preRes.BlockReason),
		}
	}

	if !req.Execute {
		return DaemonRPCResponse{
			Ok:        true,
			DryRun:    true,
			Executed:  false,
			OrderPlan: checkResp.OrderPlan,
			Message:   fmt.Sprintf("DRY_RUN_MOVE_SL %s %s %.6g -> %.6g", instId, targetPos.Side, targetPos.CurrentSlPx, req.SlPx),
		}
	}

	execCtx, execCancel := context.WithTimeout(ctx, 15*time.Second)
	syncedIds, err := d.okx.SyncPositionSl(execCtx, instId, targetPos.Side, targetPos.SlAlgoIds, targetPos.Contracts, req.SlPx)
	execCancel()
	if err != nil {
		return DaemonRPCResponse{Ok: false, DryRun: false, Error: fmt.Sprintf("MOVE_SL_EXEC_FAILED: %v", err)}
	}
	newAlgoId := ""
	if len(syncedIds) > 0 {
		newAlgoId = syncedIds[0]
	}

	reason := req.Reason
	if reason == "" {
		reason = "manual v9 sl tighten"
	}
	if uErr := d.led.UpdatePositionSlMulti(instId, req.SlPx, syncedIds, reason); uErr != nil {
		log.Printf("[v9-daemon] warning: UpdatePositionSlMulti(%s): %v", instId, uErr)
	}

	stepCtx, stepCancel := context.WithTimeout(context.Background(), 10*time.Second)
	_, _ = d.pilot.StepOnce(stepCtx, true)
	stepCancel()

	return DaemonRPCResponse{
		Ok:       true,
		DryRun:   false,
		Executed: true,
		AlgoId:   newAlgoId,
		AlgoIds:  syncedIds,
		Message:  fmt.Sprintf("SL_UPDATED %s %.6g -> %.6g (children=%d algoId=%s)", instId, targetPos.CurrentSlPx, req.SlPx, len(syncedIds), newAlgoId),
	}
}

func (d *daemonServer) handleResume(ctx context.Context, req DaemonRPCRequest) DaemonRPCResponse {
	d.opMu.Lock()
	defer d.opMu.Unlock()

	if !req.ConfirmDdReset && !req.ConfirmSlReview {
		return DaemonRPCResponse{
			Ok:    false,
			Error: "require --confirm-dd-reset and/or --confirm-sl-review to clear persistent circuit-breaker latches",
		}
	}

	var acct contracts.AccountState
	var notes []string
	if req.ConfirmDdReset {
		nextAcct, err := d.led.ConfirmDdReset()
		if err != nil {
			return DaemonRPCResponse{Ok: false, Error: fmt.Sprintf("ConfirmDdReset failed: %v", err)}
		}
		acct = nextAcct
		notes = append(notes, "dd20FlattenPaused=false (peakUnitNav rebased)")
	}
	if req.ConfirmSlReview {
		nextAcct, err := d.led.ConfirmSlStreakReview()
		if err != nil {
			return DaemonRPCResponse{Ok: false, Error: fmt.Sprintf("ConfirmSlStreakReview failed: %v", err)}
		}
		acct = nextAcct
		notes = append(notes, "slStreakPaused=false (36h SL streak window reset)")
	}

	stepCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
	_, _ = d.pilot.StepOnce(stepCtx, false)
	cancel()
	_, refreshedAcct, positions := d.pilot.LatestScan()
	if refreshedAcct.TotalEqUsd > 0 {
		acct = refreshedAcct
	}
	return DaemonRPCResponse{
		Ok:        true,
		Executed:  true,
		Account:   &acct,
		Positions: positions,
		Message:   "RESUMED: " + strings.Join(notes, "; "),
	}
}

func (d *daemonServer) handleProfile(ctx context.Context, req DaemonRPCRequest) DaemonRPCResponse {
	d.opMu.Lock()
	defer d.opMu.Unlock()

	instId := normalizeInstId(req.InstId)
	prof := strings.ToUpper(strings.TrimSpace(req.Profile))
	tpArg := req.TpPx
	if req.ClearTp {
		zero := 0.0
		tpArg = &zero
	}
	if err := d.led.UpdatePositionProfile(instId, prof, tpArg, req.StallHours); err != nil {
		return DaemonRPCResponse{Ok: false, Error: err.Error()}
	}
	stepCtx, cancel := context.WithTimeout(ctx, 3*time.Second)
	_, _ = d.pilot.StepOnce(stepCtx, false)
	cancel()
	_, _, positions := d.pilot.LatestScan()
	return DaemonRPCResponse{
		Ok:        true,
		Executed:  true,
		Positions: positions,
		Message:   fmt.Sprintf("PROFILE_UPDATED %s -> %s", instId, prof),
	}
}

func (d *daemonServer) handleWait(ctx context.Context, req DaemonRPCRequest) DaemonRPCResponse {
	since := req.SinceSeq
	if !req.HasSince {
		_, curLatest, err := d.led.ReadWakeEventsSince(0)
		if err == nil {
			since = curLatest
		}
	} else {
		events, latest, err := d.led.ReadWakeEventsSince(since)
		if err == nil && len(events) > 0 {
			return DaemonRPCResponse{Ok: true, WakeEvents: events, LatestSeq: latest}
		}
	}

	tSec := req.TimeoutSec
	if tSec <= 0 {
		tSec = 3600
	}
	deadline := time.Now().Add(time.Duration(tSec) * time.Second)
	wakePath := resolvePath(d.rootDir, d.cfg.Paths.WakeQueuePath)
	var lastSize int64 = -1
	var lastModNano int64 = -1
	if st, err := os.Stat(wakePath); err == nil {
		lastSize = st.Size()
		lastModNano = st.ModTime().UnixNano()
	}

	ticker := time.NewTicker(500 * time.Millisecond)
	defer ticker.Stop()

	for {
		if time.Now().After(deadline) {
			_, latest, _ := d.led.ReadWakeEventsSince(since)
			return DaemonRPCResponse{Ok: true, TimedOut: true, LatestSeq: latest}
		}
		select {
		case <-ctx.Done():
			_, latest, _ := d.led.ReadWakeEventsSince(since)
			return DaemonRPCResponse{Ok: true, TimedOut: true, LatestSeq: latest}
		case <-ticker.C:
			if st, err := os.Stat(wakePath); err == nil {
				sz := st.Size()
				mod := st.ModTime().UnixNano()
				if sz == lastSize && mod == lastModNano {
					continue
				}
				lastSize = sz
				lastModNano = mod
			}
			events, latest, err := d.led.ReadWakeEventsSince(since)
			if err == nil && len(events) > 0 {
				return DaemonRPCResponse{Ok: true, WakeEvents: events, LatestSeq: latest}
			}
		}
	}
}

func isOfflineSimFeed(cfg *contracts.V9Config) bool {
	if cfg == nil {
		return false
	}
	if cfg.Autonomous.DisableLiveFeedInSim {
		return true
	}
	return strings.EqualFold(strings.TrimSpace(cfg.Autonomous.ExecutionMode), "sim")
}

func main() {
	log.SetFlags(log.LstdFlags | log.Lmicroseconds)

	flags, err := parseDaemonFlags(os.Args[1:])
	if err != nil {
		fmt.Fprintf(os.Stderr, "error: %v\n", err)
		printDaemonUsage(os.Stderr)
		os.Exit(2)
	}
	if flags.Help {
		printDaemonUsage(os.Stdout)
		os.Exit(0)
	}

	rootDir, err := resolveRootDir(flags.RootDir, flags.ConfigPath)
	if err != nil {
		fmt.Fprintf(os.Stderr, "error resolving workspace root: %v\n", err)
		os.Exit(1)
	}
	cfg, err := loadConfig(rootDir, flags.ConfigPath)
	if err != nil {
		fmt.Fprintf(os.Stderr, "error loading config: %v\n", err)
		os.Exit(1)
	}

	stateDir := resolvePath(rootDir, cfg.Paths.StateDir)
	if err := os.MkdirAll(stateDir, 0o755); err != nil {
		fmt.Fprintf(os.Stderr, "error creating state dir %s: %v\n", stateDir, err)
		os.Exit(1)
	}

	pidPath := filepath.Join(stateDir, "daemon.pid")
	releasePid, err := acquirePidFile(pidPath)
	if err != nil {
		fmt.Fprintf(os.Stderr, "error: %v\n", err)
		os.Exit(1)
	}
	defer releasePid()

	ctx, stopSignals := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stopSignals()

	if err := ensureBinaryBars(ctx, rootDir, &cfg); err != nil {
		log.Printf("[v9-daemon] migrate-legacy warning: %v", err)
	}

	feed := market.NewFeed(rootDir, &cfg)
	okx := okxexec.NewAdapter(rootDir, &cfg)
	kc := kernelclient.NewClient(rootDir, &cfg)
	if isOfflineSimFeed(&cfg) {
		// Simulation workspaces are temporary. Close only a kernel we spawned.
		defer kc.Close()
	}
	led := ledger.NewManager(rootDir, &cfg)
	pilot := sentinel.NewPilot(&cfg, feed, okx, kc, led)
	pilot.SetRootDir(rootDir)
	webSrv := web.NewServer(rootDir, &cfg, pilot)

	kCtx, kCancel := context.WithTimeout(ctx, 5*time.Second)
	if err := kc.EnsureKernelServer(kCtx); err != nil {
		log.Printf("[v9-daemon] EnsureKernelServer warning: %v", err)
	}
	kCancel()

	if err := feed.BootstrapFromDisk(); err != nil {
		log.Printf("[v9-daemon] BootstrapFromDisk warning: %v", err)
	}

	if flags.Once {
		start := time.Now()
		barsSynced, syncErr := gateway.SyncMarket(ctx, feed, isOfflineSimFeed(&cfg), kc.ReloadBars)
		if syncErr != nil {
			log.Printf("[v9-daemon] --once market sync warning: %v", syncErr)
		}
		stepCtx, stepCancel := context.WithTimeout(ctx, 15*time.Second)
		scanResp, stepErr := pilot.StepOnce(stepCtx, true)
		stepCancel()
		_, acct, positions := pilot.LatestScan()
		elapsedMs := float64(time.Since(start).Microseconds()) / 1000.0
		if flags.JSON {
			out := DaemonRPCResponse{
				Ok:         stepErr == nil,
				Source:     "daemon_once",
				ElapsedUs:  time.Since(start).Microseconds(),
				Pid:        os.Getpid(),
				BarsSynced: barsSynced,
				Account:    &acct,
				Positions:  positions,
				Scan:       scanResp,
			}
			if stepErr != nil {
				out.Error = stepErr.Error()
			}
			enc, _ := json.Marshal(out)
			fmt.Println(string(enc))
		} else if stepErr == nil {
			regime := "UNKNOWN"
			candCount := 0
			if scanResp != nil {
				regime = scanResp.GlobalRegime
				candCount = len(scanResp.Candidates)
			}
			fmt.Printf("V9-DAEMON --once OK | elapsed=%.1fms | barsSynced=%d | eq=$%.2f | openPos=%d | regime=%s | candidates=%d\n",
				elapsedMs, barsSynced, acct.TotalEqUsd, len(positions), regime, candCount)
		}
		if stepErr != nil {
			fmt.Fprintf(os.Stderr, "error in --once tick: %v\n", stepErr)
			_ = kc.Close()
			os.Exit(1)
		}
		return
	}

	// Warm initial quotes & account state before serving UDS traffic (skip live OKX network in isolated sim mode).
	if !isOfflineSimFeed(&cfg) {
		initQuoteCtx, iqCancel := context.WithTimeout(ctx, 4*time.Second)
		if err := feed.SyncTickersAndBooks(initQuoteCtx, contracts.ActiveSwaps24); err != nil {
			log.Printf("[v9-daemon] initial quote sync warning: %v", err)
		}
		iqCancel()
	}

	initStepCtx, isCancel := context.WithTimeout(ctx, 12*time.Second)
	if _, err := pilot.StepOnce(initStepCtx, true); err != nil {
		log.Printf("[v9-daemon] initial StepOnce warning: %v", err)
	}
	isCancel()

	sockPath := resolvePath(rootDir, cfg.Paths.DaemonSocketPath)
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o755); err != nil {
		fmt.Fprintf(os.Stderr, "error creating socket dir: %v\n", err)
		os.Exit(1)
	}
	_ = os.Remove(sockPath)
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		fmt.Fprintf(os.Stderr, "error listening on unix socket %s: %v\n", sockPath, err)
		os.Exit(1)
	}
	_ = os.Chmod(sockPath, 0o600)
	defer func() {
		_ = ln.Close()
		_ = os.Remove(sockPath)
	}()

	srv := &daemonServer{
		rootDir:   rootDir,
		cfg:       &cfg,
		feed:      feed,
		okx:       okx,
		kc:        kc,
		led:       led,
		pilot:     pilot,
		startedAt: time.Now(),
	}

	var bgWg sync.WaitGroup
	if !isOfflineSimFeed(&cfg) {
		bgWg.Add(1)
		go func() {
			defer bgWg.Done()
			feed.RunBackgroundLoop(ctx)
		}()
	}
	bgWg.Add(3)
	go func() {
		defer bgWg.Done()
		pilot.RunLoop(ctx)
	}()
	go func() {
		defer bgWg.Done()
		if err := webSrv.Start(ctx); err != nil && ctx.Err() == nil {
			log.Printf("[v9-daemon] web server warning: %v", err)
		}
	}()
	go func() {
		defer bgWg.Done()
		srv.serveUDS(ctx, ln)
	}()

	log.Printf("[v9-daemon] READY pid=%d uds=%s web=%s", os.Getpid(), sockPath, cfg.Web.ListenAddr)

	<-ctx.Done()
	log.Printf("[v9-daemon] shutting down cleanly...")
	_ = ln.Close()
	_ = os.Remove(sockPath)

	doneCh := make(chan struct{})
	go func() {
		srv.wg.Wait()
		bgWg.Wait()
		close(doneCh)
	}()
	select {
	case <-doneCh:
	case <-time.After(2 * time.Second):
	}
}
