package web

import (
	"bufio"
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"math"
	"mime"
	"net"
	"net/http"
	"os"
	"path"
	"path/filepath"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"aether-v9/pkg/contracts"
	"aether-v9/pkg/sentinel"
)

const (
	defaultListenAddr   = "127.0.0.1:3888"
	heartbeatIntervalMs = 20 * 60 * 1000
	snapshotMaxAgeMs    = 120 * 1000
	dashboardCacheTtl   = 750 * time.Millisecond
	floorsCacheTtl      = 2 * time.Second
	standbyRetryPeriod  = 3 * time.Second
)

// swapCtVal maps each of the 24 active swaps to its OKX contract value (ctVal).
var swapCtVal = map[string]float64{
	"BTC-USDT-SWAP":   0.01,
	"ETH-USDT-SWAP":   0.1,
	"SOL-USDT-SWAP":   1.0,
	"DOGE-USDT-SWAP":  1000.0,
	"XAU-USDT-SWAP":   0.001,
	"XAG-USDT-SWAP":   0.01,
	"QQQ-USDT-SWAP":   1.0,
	"SPY-USDT-SWAP":   1.0,
	"NVDA-USDT-SWAP":  1.0,
	"MU-USDT-SWAP":    1.0,
	"MSTR-USDT-SWAP":  1.0,
	"INTC-USDT-SWAP":  1.0,
	"AMD-USDT-SWAP":   1.0,
	"GOOGL-USDT-SWAP": 1.0,
	"TSLA-USDT-SWAP":  1.0,
	"MRVL-USDT-SWAP":  1.0,
	"AAPL-USDT-SWAP":  1.0,
	"TSM-USDT-SWAP":   1.0,
	"ORCL-USDT-SWAP":  1.0,
	"AVGO-USDT-SWAP":  1.0,
	"META-USDT-SWAP":  1.0,
	"AMZN-USDT-SWAP":  1.0,
	"MSFT-USDT-SWAP":  1.0,
	"COIN-USDT-SWAP":  1.0,
}

var cryptoBetaSet = map[string]bool{
	"BTC-USDT-SWAP":  true,
	"ETH-USDT-SWAP":  true,
	"SOL-USDT-SWAP":  true,
	"DOGE-USDT-SWAP": true,
	"MSTR-USDT-SWAP": true,
	"COIN-USDT-SWAP": true,
}

// Server serves the :3888 read-only dashboard UI, legacy-compatible /api/dashboard,
// and sub-millisecond V9 real-time endpoints (/api/v9/status, /api/v9/scan).
type Server struct {
	rootDir      string
	dashboardDir string
	listenAddr   string
	cfg          *contracts.V9Config
	pilot        *sentinel.Pilot
	startedAt    time.Time

	dashMu        sync.Mutex
	dashCachedAt  time.Time
	dashCacheJSON []byte

	floorsMu       sync.Mutex
	floorsCachedAt time.Time
	floorsCache    floorsStatus
}

// NewServer constructs a lightweight read-only HTTP server for AETHER-V9.
func NewServer(rootDir string, cfg *contracts.V9Config, pilot *sentinel.Pilot) *Server {
	if strings.TrimSpace(rootDir) == "" {
		if wd, err := os.Getwd(); err == nil {
			rootDir = wd
		} else {
			rootDir = "."
		}
	}
	absRoot, err := filepath.Abs(rootDir)
	if err == nil {
		rootDir = absRoot
	}

	listenAddr := defaultListenAddr
	dashRel := "dashboard"
	if cfg != nil {
		if strings.TrimSpace(cfg.Web.ListenAddr) != "" {
			listenAddr = strings.TrimSpace(cfg.Web.ListenAddr)
		}
		if strings.TrimSpace(cfg.Web.DashboardDir) != "" {
			dashRel = strings.TrimSpace(cfg.Web.DashboardDir)
		}
	}
	dashDir := dashRel
	if !filepath.IsAbs(dashDir) {
		dashDir = filepath.Join(rootDir, dashDir)
	}
	if absDash, err := filepath.Abs(dashDir); err == nil {
		dashDir = absDash
	}

	return &Server{
		rootDir:      rootDir,
		dashboardDir: dashDir,
		listenAddr:   listenAddr,
		cfg:          cfg,
		pilot:        pilot,
		startedAt:    time.Now(),
	}
}

// Handler returns the HTTP request handler (useful for direct unit testing).
func (s *Server) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/", s.handleRequest)
	return mux
}

// Start binds cfg.Web.ListenAddr (default 127.0.0.1:3888) and serves until ctx.Done().
// If :3888 is already bound (e.g. legacy node dashboard/server.mjs), Start logs a clean
// non-fatal warning and waits in a low-frequency standby loop so v9-daemon never crashes
// and automatically takes over :3888 as soon as the legacy server stops.
func (s *Server) Start(ctx context.Context) error {
	if ctx == nil {
		ctx = context.Background()
	}
	httpSrv := &http.Server{
		Addr:              s.listenAddr,
		Handler:           s.Handler(),
		ReadHeaderTimeout: 5 * time.Second,
		ReadTimeout:       10 * time.Second,
		WriteTimeout:      15 * time.Second,
		IdleTimeout:       60 * time.Second,
		MaxHeaderBytes:    1 << 16,
	}

	ln, err := tryListen(ctx, s.listenAddr)
	if err == nil {
		log.Printf("[v9-web] dashboard listening on http://%s", s.listenAddr)
		return s.serveUntilDone(ctx, httpSrv, ln)
	}

	if ctx.Err() != nil {
		return nil
	}

	if isAddrInUse(err) {
		log.Printf("[v9-web] warning: %s already bound (legacy dashboard/server.mjs active); standing by to bind automatically when port frees", s.listenAddr)
	} else {
		log.Printf("[v9-web] warning: could not bind %s (%v); standing by for retry", s.listenAddr, err)
	}
	return s.standbyBindLoop(ctx, httpSrv)
}

func (s *Server) standbyBindLoop(ctx context.Context, httpSrv *http.Server) error {
	ticker := time.NewTicker(standbyRetryPeriod)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return nil
		case <-ticker.C:
			ln, err := tryListen(ctx, s.listenAddr)
			if err != nil {
				continue
			}
			log.Printf("[v9-web] port %s freed; dashboard now listening on http://%s", s.listenAddr, s.listenAddr)
			return s.serveUntilDone(ctx, httpSrv, ln)
		}
	}
}

func (s *Server) serveUntilDone(ctx context.Context, httpSrv *http.Server, ln net.Listener) error {
	errCh := make(chan error, 1)
	go func() {
		err := httpSrv.Serve(ln)
		if errors.Is(err, http.ErrServerClosed) {
			err = nil
		}
		errCh <- err
	}()

	select {
	case err := <-errCh:
		if err != nil {
			log.Printf("[v9-web] serve stopped: %v", err)
		}
		return err
	case <-ctx.Done():
		shutCtx, cancel := context.WithTimeout(context.Background(), 1500*time.Millisecond)
		defer cancel()
		_ = httpSrv.Shutdown(shutCtx)
		_ = <-errCh
		return nil
	}
}

func tryListen(ctx context.Context, addr string) (net.Listener, error) {
	listenCtx, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()
	var lc net.ListenConfig
	return lc.Listen(listenCtx, "tcp", addr)
}

func isAddrInUse(err error) bool {
	if err == nil {
		return false
	}
	if errors.Is(err, syscall.EADDRINUSE) {
		return true
	}
	msg := strings.ToLower(err.Error())
	return strings.Contains(msg, "address already in use") || strings.Contains(msg, "eaddrinuse")
}

// ---------------------------------------------------------------------------
// HTTP Routing & Response Helpers
// ---------------------------------------------------------------------------

func (s *Server) handleRequest(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		writeBytes(w, r, http.StatusMethodNotAllowed, "text/plain; charset=utf-8", []byte("Method not allowed"))
		return
	}

	cleanPath := path.Clean("/" + r.URL.Path)
	switch cleanPath {
	case "/", "/index.html":
		s.serveStaticFile(w, r, filepath.Join(s.dashboardDir, "index.html"), "text/html; charset=utf-8")
		return
	case "/api/dashboard", "/snapshot.json":
		s.handleDashboard(w, r)
		return
	case "/api/v9/status":
		s.handleV9Status(w, r)
		return
	case "/api/v9/scan":
		s.handleV9Scan(w, r)
		return
	}

	if strings.HasPrefix(cleanPath, "/api/") {
		writeJSON(w, r, http.StatusNotFound, map[string]any{"ok": false, "error": "NOT_FOUND"})
		return
	}

	// Serve static assets strictly confined within dashboardDir (excluding server source scripts).
	rel := strings.TrimPrefix(cleanPath, "/")
	if rel == "" || strings.HasPrefix(rel, ".") || strings.Contains(rel, "..") || strings.HasSuffix(strings.ToLower(rel), ".mjs") {
		writeBytes(w, r, http.StatusNotFound, "text/plain; charset=utf-8", []byte("Not found"))
		return
	}
	target := filepath.Join(s.dashboardDir, filepath.FromSlash(rel))
	absTarget, err := filepath.Abs(target)
	if err != nil {
		writeBytes(w, r, http.StatusNotFound, "text/plain; charset=utf-8", []byte("Not found"))
		return
	}
	relCheck, err := filepath.Rel(s.dashboardDir, absTarget)
	if err != nil || strings.HasPrefix(relCheck, "..") || filepath.IsAbs(relCheck) {
		writeBytes(w, r, http.StatusNotFound, "text/plain; charset=utf-8", []byte("Not found"))
		return
	}
	s.serveStaticFile(w, r, absTarget, detectContentType(absTarget))
}

func (s *Server) serveStaticFile(w http.ResponseWriter, r *http.Request, filePath string, contentType string) {
	f, err := os.Open(filePath)
	if err != nil {
		if os.IsNotExist(err) {
			writeBytes(w, r, http.StatusNotFound, "text/plain; charset=utf-8", []byte("Not found"))
			return
		}
		writeJSON(w, r, http.StatusInternalServerError, map[string]any{"error": err.Error()})
		return
	}
	defer f.Close()

	st, err := f.Stat()
	if err != nil || !st.Mode().IsRegular() {
		writeBytes(w, r, http.StatusNotFound, "text/plain; charset=utf-8", []byte("Not found"))
		return
	}
	w.Header().Set("Cache-Control", "no-store")
	if contentType != "" {
		w.Header().Set("Content-Type", contentType)
	}
	http.ServeContent(w, r, st.Name(), st.ModTime(), f)
}

func detectContentType(filePath string) string {
	ext := strings.ToLower(filepath.Ext(filePath))
	switch ext {
	case ".html", ".htm":
		return "text/html; charset=utf-8"
	case ".js":
		return "application/javascript; charset=utf-8"
	case ".json":
		return "application/json; charset=utf-8"
	case ".css":
		return "text/css; charset=utf-8"
	case ".svg":
		return "image/svg+xml"
	case ".txt":
		return "text/plain; charset=utf-8"
	}
	if ct := mime.TypeByExtension(ext); ct != "" {
		return ct
	}
	return "application/octet-stream"
}

func writeBytes(w http.ResponseWriter, r *http.Request, status int, contentType string, body []byte) {
	w.Header().Set("Content-Type", contentType)
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(status)
	if r.Method != http.MethodHead {
		_, _ = w.Write(body)
	}
}

func writeJSON(w http.ResponseWriter, r *http.Request, status int, payload any) {
	data, err := json.Marshal(payload)
	if err != nil {
		fallback := []byte(`{"ok":false,"error":"JSON_ENCODE_FAILED"}`)
		writeBytes(w, r, http.StatusInternalServerError, "application/json; charset=utf-8", fallback)
		return
	}
	writeBytes(w, r, status, "application/json; charset=utf-8", data)
}

// ---------------------------------------------------------------------------
// /api/v9/status & /api/v9/scan
// ---------------------------------------------------------------------------

type floorsStatus struct {
	Ok              bool   `json:"ok"`
	ExpectedSha256  string `json:"expectedSha256"`
	ActualSha256    string `json:"actualSha256"`
	GovernanceMatch bool   `json:"governanceMatch"`
	Error           string `json:"error,omitempty"`
}

type memoryStatsView struct {
	SysBytes        uint64  `json:"sysBytes"`
	SysMb           float64 `json:"sysMb"`
	RssEstBytes     uint64  `json:"rssEstBytes"`
	RssEstMb        float64 `json:"rssEstMb"`
	HeapAllocBytes  uint64  `json:"heapAllocBytes"`
	HeapAllocMb     float64 `json:"heapAllocMb"`
	HeapInuseBytes  uint64  `json:"heapInuseBytes"`
	StackInuseBytes uint64  `json:"stackInuseBytes"`
	NumGC           uint32  `json:"numGC"`
}

type statusPositionView struct {
	contracts.TrackedPosition
	CurR      float64 `json:"curR"`
	MfeR      float64 `json:"mfeR"`
	MaeR      float64 `json:"maeR"`
	HoldHours float64 `json:"holdHours"`
}

type kernelBriefView struct {
	Available            bool    `json:"available"`
	Ok                   bool    `json:"ok"`
	ElapsedUs            int64   `json:"elapsedUs"`
	GlobalRegime         string  `json:"globalRegime,omitempty"`
	SessionUs            string  `json:"sessionUs,omitempty"`
	OpenRiskPct          float64 `json:"openRiskPct"`
	ShortDriftAlert      bool    `json:"shortDriftAlert"`
	ActionableCandidates int     `json:"actionableCandidates"`
}

type v9StatusResponse struct {
	Ok          bool                   `json:"ok"`
	Version     string                 `json:"version"`
	Pid         int                    `json:"pid"`
	StartedAtMs int64                  `json:"startedAtMs"`
	NowMs       int64                  `json:"nowMs"`
	UptimeSec   float64                `json:"uptimeSec"`
	UptimeHuman string                 `json:"uptimeHuman"`
	Goroutines  int                    `json:"goroutines"`
	Memory      memoryStatsView        `json:"memory"`
	Floors      floorsStatus           `json:"floors"`
	Account     contracts.AccountState `json:"account"`
	Positions   []statusPositionView   `json:"positions"`
	Kernel      kernelBriefView        `json:"kernel"`
}

func (s *Server) handleV9Status(w http.ResponseWriter, r *http.Request) {
	now := time.Now()
	nowMs := now.UnixMilli()

	var ms runtime.MemStats
	runtime.ReadMemStats(&ms)
	rssEst := ms.HeapInuse + ms.StackInuse + ms.MSpanInuse + ms.MCacheInuse + ms.BuckHashSys + ms.GCSys + ms.OtherSys
	memView := memoryStatsView{
		SysBytes:        ms.Sys,
		SysMb:           roundTo(float64(ms.Sys)/(1024*1024), 3),
		RssEstBytes:     rssEst,
		RssEstMb:        roundTo(float64(rssEst)/(1024*1024), 3),
		HeapAllocBytes:  ms.HeapAlloc,
		HeapAllocMb:     roundTo(float64(ms.HeapAlloc)/(1024*1024), 3),
		HeapInuseBytes:  ms.HeapInuse,
		StackInuseBytes: ms.StackInuse,
		NumGC:           ms.NumGC,
	}

	floors := s.verifyFloorsCached()

	var scanResp *contracts.KernelScanResponse
	var acct contracts.AccountState
	var tracked []contracts.TrackedPosition
	if s.pilot != nil {
		scanResp, acct, tracked = s.pilot.LatestScan()
	}
	if acct.TotalEqUsd <= 0 && acct.UnitNav <= 0 {
		acct = s.fallbackAccountStateFromDisk()
	}
	if acct.InFlightOpenSymbols == nil {
		acct.InFlightOpenSymbols = []string{}
	}
	sanitizeAccountState(&acct)

	if len(tracked) == 0 && s.pilot == nil {
		tracked = s.readTrackedPositionsFromDisk()
	}

	posViews := make([]statusPositionView, 0, len(tracked))
	for _, p := range tracked {
		if p.Contracts <= 0 {
			continue
		}
		sanitizeTrackedPosition(&p)
		curR, mfeR, maeR := computeOriginalR(p)
		holdHrs := 0.0
		if p.OpenedAtMs > 0 && nowMs > p.OpenedAtMs {
			holdHrs = roundTo(float64(nowMs-p.OpenedAtMs)/3600000.0, 3)
		}
		if p.Profile == "" {
			p.Profile = s.defaultProfile()
		}
		posViews = append(posViews, statusPositionView{
			TrackedPosition: p,
			CurR:            roundTo(curR, 4),
			MfeR:            roundTo(mfeR, 4),
			MaeR:            roundTo(maeR, 4),
			HoldHours:       holdHrs,
		})
	}

	kView := kernelBriefView{}
	if scanResp != nil {
		actionable := 0
		for _, c := range scanResp.Candidates {
			if c.Actionable {
				actionable++
			}
		}
		kView = kernelBriefView{
			Available:            true,
			Ok:                   scanResp.Ok,
			ElapsedUs:            scanResp.ElapsedUs,
			GlobalRegime:         scanResp.GlobalRegime,
			SessionUs:            scanResp.SessionUs,
			OpenRiskPct:          cleanFloat(scanResp.OpenRiskPct),
			ShortDriftAlert:      scanResp.ShortDriftAlert,
			ActionableCandidates: actionable,
		}
	}

	version := "9.0.0"
	if s.cfg != nil && strings.TrimSpace(s.cfg.Version) != "" {
		version = s.cfg.Version
	}

	uptime := now.Sub(s.startedAt)
	if uptime < 0 {
		uptime = 0
	}

	resp := v9StatusResponse{
		Ok:          floors.Ok && !acct.KillSwitch,
		Version:     version,
		Pid:         os.Getpid(),
		StartedAtMs: s.startedAt.UnixMilli(),
		NowMs:       nowMs,
		UptimeSec:   roundTo(uptime.Seconds(), 3),
		UptimeHuman: uptime.Truncate(time.Second).String(),
		Goroutines:  runtime.NumGoroutine(),
		Memory:      memView,
		Floors:      floors,
		Account:     acct,
		Positions:   posViews,
		Kernel:      kView,
	}
	writeJSON(w, r, http.StatusOK, resp)
}

func (s *Server) handleV9Scan(w http.ResponseWriter, r *http.Request) {
	if s.pilot != nil {
		scanResp, _, _ := s.pilot.LatestScan()
		if scanResp != nil {
			out := sanitizeScanResponse(*scanResp)
			writeJSON(w, r, http.StatusOK, out)
			return
		}
	}

	floors := s.verifyFloorsCached()
	warming := contracts.KernelScanResponse{
		Ok:               false,
		Error:            "SCAN_WARMING_UP",
		ElapsedUs:        0,
		FloorsOk:         floors.Ok,
		FloorsSha256:     floors.ActualSha256,
		ClusterRegimes:   map[string]string{},
		EffectiveWeights: map[string]float64{},
		ExitActions:      []contracts.ExitAction{},
		Candidates:       []contracts.EntryCandidate{},
	}
	writeJSON(w, r, http.StatusOK, warming)
}

func (s *Server) verifyFloorsCached() floorsStatus {
	s.floorsMu.Lock()
	defer s.floorsMu.Unlock()
	if !s.floorsCachedAt.IsZero() && time.Since(s.floorsCachedAt) < floorsCacheTtl {
		return s.floorsCache
	}

	floorsPath := s.resolvePath(s.pathOrDefault(func(p *contracts.V9Config) string { return p.Paths.ImmutableFloorsPath }, "scripts/immutable_floors.mjs"))
	govPath := s.resolvePath(s.pathOrDefault(func(p *contracts.V9Config) string { return p.Paths.GovernancePath }, "state/governance.json"))

	res := floorsStatus{
		ExpectedSha256: contracts.ExpectedFloorsSha256,
	}
	raw, err := os.ReadFile(floorsPath)
	if err != nil {
		res.Error = fmt.Sprintf("read immutable_floors.mjs: %v", err)
		s.floorsCache = res
		s.floorsCachedAt = time.Now()
		return res
	}
	sum := sha256.Sum256(raw)
	actual := hex.EncodeToString(sum[:])
	res.ActualSha256 = actual

	govMatch := true
	if govBytes, err := os.ReadFile(govPath); err == nil {
		var gov struct {
			FloorsSha256 string `json:"floorsSha256"`
		}
		if json.Unmarshal(govBytes, &gov) == nil && strings.TrimSpace(gov.FloorsSha256) != "" {
			govMatch = strings.EqualFold(strings.TrimSpace(gov.FloorsSha256), actual)
		}
	}
	res.GovernanceMatch = govMatch
	res.Ok = strings.EqualFold(actual, contracts.ExpectedFloorsSha256) && govMatch
	if !res.Ok && res.Error == "" {
		res.Error = "FLOORS_SHA256_MISMATCH"
	}

	s.floorsCache = res
	s.floorsCachedAt = time.Now()
	return res
}

// computeOriginalR strictly divides by immutable InitialRiskDistPx (P14 fix).
func computeOriginalR(p contracts.TrackedPosition) (curR, mfeR, maeR float64) {
	rUnit := p.InitialRiskDistPx
	if !(rUnit > 1e-8) {
		if p.EntryPx > 0 && p.CurrentSlPx > 0 && math.Abs(p.EntryPx-p.CurrentSlPx) > 1e-8 {
			rUnit = math.Abs(p.EntryPx - p.CurrentSlPx)
		} else if p.EntryPx > 0 {
			rUnit = p.EntryPx * 0.025
		} else {
			rUnit = 1.0
		}
	}
	sideSign := 1.0
	if strings.EqualFold(p.Side, "short") || strings.EqualFold(p.Side, "sell") {
		sideSign = -1.0
	}
	if p.EntryPx > 0 && p.MarkPx > 0 {
		curR = sideSign * (p.MarkPx - p.EntryPx) / rUnit
	}
	bestPx := p.BestPx
	if sideSign > 0 {
		if p.MarkPx > bestPx {
			bestPx = p.MarkPx
		}
	} else {
		if bestPx <= 0 || (p.MarkPx > 0 && p.MarkPx < bestPx) {
			bestPx = p.MarkPx
		}
	}
	if p.EntryPx > 0 && bestPx > 0 {
		mfeR = sideSign * (bestPx - p.EntryPx) / rUnit
	}
	if curR > mfeR {
		mfeR = curR
	}
	if mfeR < 0 {
		mfeR = 0
	}

	worstPx := p.WorstPx
	if sideSign > 0 {
		if worstPx <= 0 || (p.MarkPx > 0 && p.MarkPx < worstPx) {
			worstPx = p.MarkPx
		}
	} else {
		if p.MarkPx > worstPx {
			worstPx = p.MarkPx
		}
	}
	if p.EntryPx > 0 && worstPx > 0 {
		maeR = sideSign * (worstPx - p.EntryPx) / rUnit
	}
	if curR < maeR {
		maeR = curR
	}
	if maeR > 0 {
		maeR = 0
	}
	return cleanFloat(curR), cleanFloat(mfeR), cleanFloat(maeR)
}

// ---------------------------------------------------------------------------
// /api/dashboard — 100% Schema-Compatible with dashboard/server.mjs & index.html
// ---------------------------------------------------------------------------

type dashboardResponse struct {
	Meta          dashboardMeta       `json:"meta"`
	Account       dashboardAccount    `json:"account"`
	Nav           dashboardNav        `json:"nav"`
	Heartbeat     any                 `json:"heartbeat"`
	ShadowLedger  any                 `json:"shadowLedger"`
	EvolveSummary any                 `json:"evolveSummary"`
	History       []historyPoint      `json:"history"`
	Positions     []dashboardPosition `json:"positions"` // nil marshals as null when snapshot unavailable; [] when empty
	SpotHoldings  spotHoldingsView    `json:"spotHoldings"`
	OpenOrders    any                 `json:"openOrders"`
	ClosedTrades  any                 `json:"closedTrades"`
	RecentFills   any                 `json:"recentFills"`
	Intel         any                 `json:"intel"`
	Stats         *tradeStatsView     `json:"stats"`
}

type dashboardMeta struct {
	SchemaVersion string   `json:"schemaVersion"`
	AccountLabel  string   `json:"accountLabel"`
	UID           *string  `json:"uid"`
	Status        string   `json:"status"`
	GenomeID      *string  `json:"genomeId"`
	AsOf          any      `json:"asOf"`
	AgeMs         *int64   `json:"ageMs"`
	SnapshotCode  string   `json:"snapshotCode"`
	SnapshotOk    bool     `json:"snapshotOk"`
	Stale         bool     `json:"stale"`
	HeartbeatCode string   `json:"heartbeatCode"`
	HeartbeatAt   *int64   `json:"heartbeatAt"`
	ApiState      string   `json:"apiState"`
	Mode          string   `json:"mode"`
	Errors        []string `json:"errors"`
}

type ccyBalanceView struct {
	Eq            *float64 `json:"eq"`
	Avail         *float64 `json:"avail"`
	SpendableUsd  *float64 `json:"spendableUsd"`
	UsdValue      *float64 `json:"usdValue"`
	WeightPct     *float64 `json:"weightPct"`
	NominalMixPct *float64 `json:"nominalMixPct"`
}

type dashboardAccount struct {
	TotalEqUsd *float64                  `json:"totalEqUsd"`
	Currencies map[string]ccyBalanceView `json:"currencies"`
	UplUsd     *float64                  `json:"uplUsd"`
	LiveRisk   any                       `json:"liveRisk"`
	Health     any                       `json:"health"`
}

type dashboardNav struct {
	UnitNav     *float64 `json:"unitNav"`
	PeakUnitNav *float64 `json:"peakUnitNav"`
	DdPct       *float64 `json:"ddPct"`
	TwrPct      *float64 `json:"twrPct"`
	Units       *float64 `json:"units"`
	Status      *string  `json:"status"`
}

type historyPoint struct {
	Ts            int64    `json:"ts"`
	TotalEqUsd    *float64 `json:"totalEqUsd,omitempty"`
	UnitNav       *float64 `json:"unitNav,omitempty"`
	DdPct         *float64 `json:"ddPct,omitempty"`
	CombinedEqUsd *float64 `json:"combinedEqUsd,omitempty"`
}

type spotHoldingItem struct {
	Ccy                 string   `json:"ccy"`
	Account             string   `json:"account"`
	Kind                string   `json:"kind"`
	Bal                 float64  `json:"bal"`
	AvailBal            float64  `json:"availBal"`
	FrozenBal           float64  `json:"frozenBal"`
	UsdPx               *float64 `json:"usdPx"`
	UsdValue            *float64 `json:"usdValue"`
	Note                string   `json:"note"`
	WeightSubAccountPct *float64 `json:"weightSubAccountPct"`
}

type spotHoldingsView struct {
	Available         bool              `json:"available"`
	FetchedAt         *int64            `json:"fetchedAt"`
	Status            string            `json:"status"`
	Error             *string           `json:"error"`
	TradingEqUsd      *float64          `json:"tradingEqUsd"`
	FundingTotalUsd   *float64          `json:"fundingTotalUsd"`
	ValuationTotalUsd *float64          `json:"valuationTotalUsd"`
	CombinedTotalUsd  *float64          `json:"combinedTotalUsd"`
	DustCount         int               `json:"dustCount"`
	Holdings          []spotHoldingItem `json:"holdings"`
}

type stopOrderView struct {
	TriggerPx     *float64 `json:"triggerPx"`
	TriggerBasis  *string  `json:"triggerBasis"`
	State         *string  `json:"state"`
	Side          *string  `json:"side"`
	Size          any      `json:"size"`
	CloseFraction any      `json:"closeFraction"`
}

type tpOrderView struct {
	Px any `json:"px"`
	Sz any `json:"sz"`
}

type dashboardPosition struct {
	Kind        string          `json:"kind"`
	InstId      string          `json:"instId"`
	Side        string          `json:"side"`
	Sz          float64         `json:"sz"`
	Lever       *float64        `json:"lever"`
	AvgPx       *float64        `json:"avgPx"`
	MarkPx      *float64        `json:"markPx"`
	Ccy         *string         `json:"ccy"`
	Margin      *float64        `json:"margin"`
	MarginUsd   *float64        `json:"marginUsd"`
	NotionalUsd *float64        `json:"notionalUsd"`
	Upl         *float64        `json:"upl"`
	UplUsd      *float64        `json:"uplUsd"`
	UplRatioPct *float64        `json:"uplRatioPct"`
	StopOrders  []stopOrderView `json:"stopOrders"`
	TpOrders    []tpOrderView   `json:"tpOrders"`
	LiqPx       *float64        `json:"liqPx"`
	Thesis      *string         `json:"thesis"`
}

type tradeStatsView struct {
	Wins         int      `json:"wins"`
	Losses       int      `json:"losses"`
	Breakevens   int      `json:"breakevens"`
	ProfitFactor *float64 `json:"profitFactor"`
	WinRatePct   *float64 `json:"winRatePct"`
}

func (s *Server) handleDashboard(w http.ResponseWriter, r *http.Request) {
	s.dashMu.Lock()
	if len(s.dashCacheJSON) > 0 && time.Since(s.dashCachedAt) < dashboardCacheTtl {
		cached := s.dashCacheJSON
		s.dashMu.Unlock()
		writeBytes(w, r, http.StatusOK, "application/json; charset=utf-8", cached)
		return
	}
	s.dashMu.Unlock()

	payload := s.buildDashboardData(time.Now().UnixMilli())
	encoded, err := json.Marshal(payload)
	if err != nil {
		writeJSON(w, r, http.StatusInternalServerError, map[string]any{"error": err.Error()})
		return
	}

	s.dashMu.Lock()
	s.dashCacheJSON = encoded
	s.dashCachedAt = time.Now()
	s.dashMu.Unlock()

	writeBytes(w, r, http.StatusOK, "application/json; charset=utf-8", encoded)
}

func (s *Server) buildDashboardData(nowMs int64) dashboardResponse {
	legacyStateDir := s.resolvePath(s.pathOrDefault(func(c *contracts.V9Config) string { return c.Paths.LegacyStateDir }, "state"))
	v9StateDir := s.resolvePath(s.pathOrDefault(func(c *contracts.V9Config) string { return c.Paths.StateDir }, "state/v9"))
	memoryDir := s.resolvePath(s.pathOrDefault(func(c *contracts.V9Config) string { return c.Paths.MemoryDir }, "memory"))

	var errs []string
	seenErr := map[string]bool{}
	addErr := func(msg string) {
		if !seenErr[msg] {
			seenErr[msg] = true
			errs = append(errs, msg)
		}
	}

	rawSnap, snapCode, snapOk, snapStale, snapAgeMs := readLiveSnapshotFromDisk(filepath.Join(legacyStateDir, "live_snapshot.json"), nowMs)
	heartbeatMap := readOptionalMap(legacyStateDir, "heartbeat.json", addErr)
	navLedgerMap := readOptionalMap(legacyStateDir, "nav_ledger.json", addErr)
	shadowLedgerMap := readOptionalMap(legacyStateDir, "shadow_ledger.json", addErr)
	portfolioMap := readOptionalMap(legacyStateDir, "portfolio.json", addErr)
	paramsMap := readOptionalMap(legacyStateDir, "strategy_params.json", addErr)
	thesesMap := readOptionalMap(memoryDir, "active_theses.json", addErr)
	intelMap := readOptionalMap(memoryDir, "intel_latest.json", addErr)
	eqHistoryRows := readEquityHistoryJsonl(filepath.Join(legacyStateDir, "equity_history.jsonl"), addErr)

	// Evolution summary: prefer V9 Rust WFO report, then legacy evolve_summary.json / state/evo/evolution_latest.json.
	evolveSummary := readOptionalAny(v9StateDir, "evolution_latest.json", nil)
	if evolveSummary == nil {
		evolveSummary = readOptionalAny(legacyStateDir, "evolve_summary.json", addErr)
	}
	if evolveSummary == nil {
		evolveSummary = readOptionalAny(filepath.Join(legacyStateDir, "evo"), "evolution_latest.json", nil)
	}

	// Verify sandbox UID isolation on disk snapshot (matches server.mjs:360-362).
	wrongAccount := false
	expectedUID := s.cfgAccountUID()
	if rawSnap != nil && expectedUID != "" {
		snapUid := asString(rawSnap["accountUid"])
		capMap := asMap(rawSnap["capitalSnapshot"])
		capUid, hasCapUid := "", false
		if capMap != nil {
			if rawCapUid, ok := capMap["accountUid"]; ok {
				hasCapUid = true
				capUid = asString(rawCapUid)
			}
		}
		if (snapUid != "" && snapUid != expectedUID) || (hasCapUid && capUid != "" && capUid != expectedUID) {
			wrongAccount = true
		}
	}
	var snapshot map[string]any
	if !wrongAccount && (snapOk || snapStale) {
		snapshot = rawSnap
	}
	if wrongAccount {
		snapCode = "ACCOUNT_UID_MISMATCH"
		snapOk = false
	}

	// Query live V9 sentinel pilot (in-memory <0.05ms).
	var scanResp *contracts.KernelScanResponse
	var liveAcct contracts.AccountState
	var livePositions []contracts.TrackedPosition
	if s.pilot != nil {
		scanResp, liveAcct, livePositions = s.pilot.LatestScan()
	}
	pilotActive := s.pilot != nil && (scanResp != nil || liveAcct.TotalEqUsd > 0 || liveAcct.UnitNav > 0)

	// Build account & TWR NAV views, overlaying live V9 pilot state when active.
	account := buildAccountData(snapshot, pilotActive, liveAcct, livePositions, scanResp)
	nav := buildNavData(navLedgerMap, asMap(mapGet(snapshot, "capitalSnapshot")), pilotActive, liveAcct)

	// Heartbeat inspection + live V9 daemon heartbeat synthesis when pilot is active.
	hbCode, hbTs := inspectHeartbeat(heartbeatMap, nowMs)
	var hbOut any
	if hbTs != nil {
		hbOut = heartbeatMap
	}
	mode := "UNKNOWN"
	apiState := "UNKNOWN"
	if hbCode == "OK" && heartbeatMap != nil && (snapshot == nil || *hbTs > valueOrZero(asTimeMsPtr(snapshot["asOf"]))) {
		mode = firstNonEmpty(asString(heartbeatMap["mode"]), asString(mapGet(snapshot, "mode")), "UNKNOWN")
		apiState = firstNonEmpty(asString(heartbeatMap["apiState"]), asString(mapGet(snapshot, "apiState")), "UNKNOWN")
	} else {
		mode = firstNonEmpty(asString(mapGet(snapshot, "mode")), asString(mapGet(heartbeatMap, "mode")), "UNKNOWN")
		apiState = firstNonEmpty(asString(mapGet(snapshot, "apiState")), asString(mapGet(heartbeatMap, "apiState")), "UNKNOWN")
	}

	var metaAsOf any = mapGet(snapshot, "asOf")
	if metaAsOf == nil {
		metaAsOf = mapGet(snapshot, "writtenAtMs")
	}
	ageOut := snapAgeMs

	if pilotActive {
		hbCode = "OK"
		hbTs = float64ToInt64Ptr(nowMs)
		apiState = "HEALTHY"
		if len(livePositions) > 0 {
			mode = "BATTLE"
		} else if mode == "UNKNOWN" || mode == "" {
			mode = "CRUISE"
		}
		if !snapOk || snapStale || metaAsOf == nil {
			snapCode = "OK"
			snapOk = true
			snapStale = false
			metaAsOf = nowMs
			zero := int64(0)
			ageOut = &zero
		}
		hbOut = map[string]any{
			"schemaVersion": "v7.0",
			"ts":            nowMs,
			"iso":           time.UnixMilli(nowMs).UTC().Format(time.RFC3339Nano),
			"mode":          mode,
			"apiState":      apiState,
			"daemonPid":     os.Getpid(),
			"unitNav":       nav.UnitNav,
			"peakUnitNav":   nav.PeakUnitNav,
			"ddPct":         nav.DdPct,
			"openPerps":     len(livePositions),
			"openOptions":   0,
			"llmTokensUsed": 0,
		}
	}

	// Spot & funding holdings (reads local snapshot funding section if present; zero Node CLI spawns).
	fundingMap := asMap(mapGet(snapshot, "fundingSnapshot"))
	if fundingMap == nil {
		if br := asMap(mapGet(snapshot, "balanceRaw")); br != nil && br["funding"] != nil {
			fundingMap = br
		}
	}
	spotHoldings := buildSpotAndFundingData(snapshot, fundingMap, account.TotalEqUsd)

	// Historical chart series with Funding transfer interpolation (combinedEqUsd).
	history := buildChartHistory(eqHistoryRows, navLedgerMap, snapshot, account, nav, spotHoldings, pilotActive, nowMs)

	// Open positions & active orders.
	var positions []dashboardPosition
	if pilotActive {
		positions = buildPositionsFromV9(livePositions, snapshot, thesesMap, s.defaultProfile())
	} else if snapshot != nil {
		_, hasSwaps := snapshot["swapPositions"].([]any)
		_, hasOpts := snapshot["optionPositions"].([]any)
		if hasSwaps && hasOpts {
			positions = buildPositionsFromSnapshot(snapshot, thesesMap)
		}
	}

	var openOrders any
	if snapshot != nil && snapshot["openOrders"] != nil {
		openOrders = snapshot["openOrders"]
	} else if pilotActive {
		openOrders = []any{}
	}

	// Closed trades, recent fills & win-rate stats.
	closedTrades := mapGet(snapshot, "closedTrades")
	if closedTrades == nil {
		closedTrades = mapGet(snapshot, "positionsHistory")
	}
	if closedTrades == nil {
		if v9Trades := readV9TradesJsonl(filepath.Join(v9StateDir, "trades.jsonl")); len(v9Trades) > 0 {
			closedTrades = v9Trades
		}
	}
	recentFills := mapGet(snapshot, "recentFills")
	if recentFills == nil {
		recentFills = mapGet(snapshot, "fills")
	}
	stats := computeTradeStats(closedTrades)

	// Enrich intel with live V9 market F&G and Rust kernel regime summary when available.
	intelOut := enrichIntel(intelMap, v9StateDir, scanResp)

	// Metadata assembly.
	acctLabel := firstNonEmpty(
		asString(nestedGet(portfolioMap, "account", "label")),
		s.cfgAccountLabel(),
		"sandbox",
	)
	var uidPtr *string
	if rawUid := asString(mapGet(snapshot, "accountUid")); rawUid != "" {
		uidPtr = strPtr(rawUid)
	} else if pilotActive && expectedUID != "" {
		uidPtr = strPtr(expectedUID)
	}

	mandateStatus := firstNonEmpty(asString(nestedGet(portfolioMap, "mandate", "status")), "UNKNOWN")
	if pilotActive && liveAcct.KillSwitch {
		mandateStatus = "KILL_SWITCH"
	}

	genomeID := s.resolveActiveGenomeID(v9StateDir, paramsMap)
	if errs == nil {
		errs = []string{}
	}

	return dashboardResponse{
		Meta: dashboardMeta{
			SchemaVersion: "v7.0", // Required by dashboard/index.html:484
			AccountLabel:  acctLabel,
			UID:           uidPtr,
			Status:        mandateStatus,
			GenomeID:      genomeID,
			AsOf:          metaAsOf,
			AgeMs:         ageOut,
			SnapshotCode:  snapCode,
			SnapshotOk:    snapOk,
			Stale:         snapStale,
			HeartbeatCode: hbCode,
			HeartbeatAt:   hbTs,
			ApiState:      apiState,
			Mode:          mode,
			Errors:        errs,
		},
		Account:       account,
		Nav:           nav,
		Heartbeat:     hbOut,
		ShadowLedger:  buildShadowSummary(shadowLedgerMap, nowMs),
		EvolveSummary: evolveSummary,
		History:       history,
		Positions:     positions,
		SpotHoldings:  spotHoldings,
		OpenOrders:    openOrders,
		ClosedTrades:  closedTrades,
		RecentFills:   recentFills,
		Intel:         intelOut,
		Stats:         stats,
	}
}

// ---------------------------------------------------------------------------
// Dashboard Domain Builders (Exact Parity with dashboard/server.mjs)
// ---------------------------------------------------------------------------

func buildAccountData(
	snapshot map[string]any,
	pilotActive bool,
	liveAcct contracts.AccountState,
	livePositions []contracts.TrackedPosition,
	scanResp *contracts.KernelScanResponse,
) dashboardAccount {
	capMap := asMap(mapGet(snapshot, "capitalSnapshot"))
	tradingMap := asMap(nestedGet(snapshot, "balanceRaw", "trading"))

	totalEqUsd := firstFloatPtr(
		asFloatPtr(mapGet(capMap, "totalEqUsd")),
		asFloatPtr(mapGet(tradingMap, "totalEq")),
	)
	if pilotActive && liveAcct.TotalEqUsd > 0 {
		totalEqUsd = floatPtr(cleanFloat(liveAcct.TotalEqUsd))
	}

	details := asSlice(mapGet(tradingMap, "details"))
	eqByCcy := asMap(mapGet(capMap, "equityByCcy"))
	availByCcy := asMap(mapGet(capMap, "availByCcy"))
	eqUsdByCcy := asMap(mapGet(capMap, "equityUsdByCcy"))
	capFx := asMap(mapGet(capMap, "fx"))

	currencies := make(map[string]ccyBalanceView, 2)
	for _, ccy := range []string{"USDT", "USDC"} {
		var row map[string]any
		for _, item := range details {
			m := asMap(item)
			if strings.EqualFold(asString(mapGet(m, "ccy")), ccy) {
				row = m
				break
			}
		}
		balRaw := mapGet(eqByCcy, ccy)
		balMap := asMap(balRaw)
		eq := firstFloatPtr(
			asFloatPtr(mapGet(balMap, "eq")),
			asFloatPtr(balRaw),
			asFloatPtr(mapGet(row, "eq")),
		)
		availRaw := mapGet(availByCcy, ccy)
		availMap := asMap(availRaw)
		avail := firstFloatPtr(
			asFloatPtr(mapGet(availMap, "availEq")),
			asFloatPtr(availRaw),
			asFloatPtr(mapGet(row, "availEq")),
		)
		spendableUsd := asFloatPtr(mapGet(availMap, "spendableUsd"))
		fx := firstFloatPtr(
			asFloatPtr(mapGet(capFx, ccy)),
			asFloatPtr(mapGet(capFx, strings.ToLower(ccy)+"Usd")),
		)
		usdVal := firstFloatPtr(
			asFloatPtr(mapGet(eqUsdByCcy, ccy)),
			asFloatPtr(mapGet(balMap, "equityUsd")),
			asFloatPtr(mapGet(balMap, "eqUsd")),
			asFloatPtr(mapGet(row, "eqUsd")),
		)
		if usdVal == nil && eq != nil && fx != nil && *fx > 0 {
			usdVal = floatPtr(cleanFloat((*eq) * (*fx)))
		}
		if pilotActive && liveAcct.TotalEqUsd > 0 && eq == nil {
			if ccy == "USDT" {
				eq = floatPtr(cleanFloat(liveAcct.TotalEqUsd))
				avail = floatPtr(cleanFloat(liveAcct.AvailUsdtUsd))
				spendableUsd = floatPtr(cleanFloat(liveAcct.AvailUsdtUsd))
				usdVal = floatPtr(cleanFloat(liveAcct.TotalEqUsd))
			} else if ccy == "USDC" {
				eq = floatPtr(0)
				avail = floatPtr(0)
				spendableUsd = floatPtr(0)
				usdVal = floatPtr(0)
			}
		} else if pilotActive && ccy == "USDT" && liveAcct.AvailUsdtUsd > 0 {
			avail = floatPtr(cleanFloat(liveAcct.AvailUsdtUsd))
			spendableUsd = floatPtr(cleanFloat(liveAcct.AvailUsdtUsd))
		}

		var weightPct *float64
		if totalEqUsd != nil && *totalEqUsd > 0 && usdVal != nil {
			weightPct = floatPtr(cleanFloat(100.0 * (*usdVal) / (*totalEqUsd)))
		}
		currencies[ccy] = ccyBalanceView{
			Eq:           cleanFloatPtr(eq),
			Avail:        cleanFloatPtr(avail),
			SpendableUsd: cleanFloatPtr(spendableUsd),
			UsdValue:     cleanFloatPtr(usdVal),
			WeightPct:    cleanFloatPtr(weightPct),
		}
	}

	usdtView := currencies["USDT"]
	usdcView := currencies["USDC"]
	if usdtView.Eq != nil && usdcView.Eq != nil {
		nomTotal := *usdtView.Eq + *usdcView.Eq
		if nomTotal > 0 {
			usdtView.NominalMixPct = floatPtr(cleanFloat(100.0 * (*usdtView.Eq) / nomTotal))
			usdcView.NominalMixPct = floatPtr(cleanFloat(100.0 * (*usdcView.Eq) / nomTotal))
			currencies["USDT"] = usdtView
			currencies["USDC"] = usdcView
		}
	}

	uplUsd := asFloatPtr(mapGet(tradingMap, "uplUsd"))
	if pilotActive && len(livePositions) > 0 {
		sumUpl := 0.0
		for _, p := range livePositions {
			sumUpl += cleanFloat(p.UplUsd)
		}
		uplUsd = floatPtr(cleanFloat(sumUpl))
	}

	liveRisk := mapGet(snapshot, "liveRisk")
	if liveRisk == nil {
		liveRisk = mapGet(capMap, "liveRisk")
	}
	if pilotActive && totalEqUsd != nil && *totalEqUsd > 0 {
		liveRisk = computeLiveRiskView(*totalEqUsd, livePositions, scanResp)
	}

	return dashboardAccount{
		TotalEqUsd: cleanFloatPtr(totalEqUsd),
		Currencies: currencies,
		UplUsd:     cleanFloatPtr(uplUsd),
		LiveRisk:   liveRisk,
		Health:     mapGet(capMap, "health"),
	}
}

// computeLiveRiskView produces percentage-point risk metrics (0..12 scale) required by dashboard/index.html:573.
func computeLiveRiskView(totalEqUsd float64, positions []contracts.TrackedPosition, scanResp *contracts.KernelScanResponse) map[string]any {
	totalRiskUsd := 0.0
	cbLongUsd := 0.0
	cbShortUsd := 0.0
	for _, p := range positions {
		if p.Contracts <= 0 {
			continue
		}
		ctVal := instCtVal(p.InstId)
		px := p.MarkPx
		if px <= 0 {
			px = p.EntryPx
		}
		notional := p.Contracts * ctVal * px
		isLong := !strings.EqualFold(p.Side, "short")
		sideSign := 1.0
		if !isLong {
			sideSign = -1.0
		}

		var riskUsd float64
		beLocked := p.CurrentSlPx > 0 && sideSign*(p.CurrentSlPx-p.EntryPx) >= 0 && p.SlCoveredContracts >= p.Contracts*0.999
		if beLocked {
			riskUsd = 0
		} else if p.CurrentSlPx > 0 && p.EntryPx > 0 {
			riskUsd = math.Abs(p.EntryPx-p.CurrentSlPx)*p.Contracts*ctVal + notional*0.0005
		} else if p.MarginUsd > 0 {
			riskUsd = p.MarginUsd
		} else {
			riskUsd = notional * 0.20
		}
		totalRiskUsd += riskUsd
		if cryptoBetaSet[p.InstId] {
			if isLong {
				cbLongUsd += riskUsd
			} else {
				cbShortUsd += riskUsd
			}
		}
	}

	totalPct := 0.0
	cbLongPct := 0.0
	cbShortPct := 0.0
	if totalEqUsd > 0 {
		totalPct = 100.0 * totalRiskUsd / totalEqUsd
		cbLongPct = 100.0 * cbLongUsd / totalEqUsd
		cbShortPct = 100.0 * cbShortUsd / totalEqUsd
	} else if scanResp != nil {
		totalPct = normalizePctPoints(scanResp.OpenRiskPct)
		cbLongPct = normalizePctPoints(scanResp.CryptoBetaLongPct)
		cbShortPct = normalizePctPoints(scanResp.CryptoBetaShortPct)
	}

	return map[string]any{
		"equity":                 cleanFloat(totalEqUsd),
		"totalOpenRiskUsd":       cleanFloat(totalRiskUsd),
		"totalOpenRiskPct":       cleanFloat(totalPct),
		"cryptoBetaLongRiskUsd":  cleanFloat(cbLongUsd),
		"cryptoBetaShortRiskUsd": cleanFloat(cbShortUsd),
		"cryptoBetaLongRiskPct":  cleanFloat(cbLongPct),
		"cryptoBetaShortRiskPct": cleanFloat(cbShortPct),
	}
}

func normalizePctPoints(v float64) float64 {
	v = cleanFloat(v)
	// Rust types use 0.120 = 12% if ratio; if > 0 and <= 0.50 when representing cap ratio, scale to percentage points.
	if v > 0 && v <= 0.5 {
		return v * 100.0
	}
	return v
}

func buildNavData(ledger map[string]any, capital map[string]any, pilotActive bool, liveAcct contracts.AccountState) dashboardNav {
	src := ledger
	if src == nil {
		src = capital
	}
	unitNav := asFloatPtr(mapGet(src, "unitNav"))
	peakUnitNav := asFloatPtr(mapGet(src, "peakUnitNav"))
	ddPct := asFloatPtr(mapGet(src, "ddPct"))
	initial := asFloatPtr(mapGet(src, "initialUnitNav"))
	twrPct := asFloatPtr(mapGet(src, "twrPct"))
	units := asFloatPtr(mapGet(src, "units"))
	var statusPtr *string
	if s := asString(mapGet(src, "status")); s != "" {
		statusPtr = strPtr(s)
	}

	if pilotActive && liveAcct.UnitNav > 0 {
		unitNav = floatPtr(cleanFloat(liveAcct.UnitNav))
		if liveAcct.PeakUnitNav > 0 {
			peakUnitNav = floatPtr(cleanFloat(liveAcct.PeakUnitNav))
		}
		ddPct = floatPtr(cleanFloat(liveAcct.TwrDdPct))
		if statusPtr == nil {
			statusPtr = strPtr("HEALTHY")
		}
	}

	if ddPct == nil && unitNav != nil && peakUnitNav != nil && *peakUnitNav > 0 {
		ddPct = floatPtr(cleanFloat((1.0 - (*unitNav)/(*peakUnitNav)) * 100.0))
	}
	if twrPct == nil && initial != nil && *initial > 0 && unitNav != nil {
		twrPct = floatPtr(cleanFloat(((*unitNav)/(*initial) - 1.0) * 100.0))
	}

	return dashboardNav{
		UnitNav:     cleanFloatPtr(unitNav),
		PeakUnitNav: cleanFloatPtr(peakUnitNav),
		DdPct:       cleanFloatPtr(ddPct),
		TwrPct:      cleanFloatPtr(twrPct),
		Units:       cleanFloatPtr(units),
		Status:      statusPtr,
	}
}

func buildSpotAndFundingData(snapshot map[string]any, fundingSnapshot map[string]any, tradingTotalEqUsd *float64) spotHoldingsView {
	fxMap := asMap(mapGet(snapshot, "fx"))
	fxPrices := asMap(mapGet(fxMap, "pricesUsd"))
	priceUsdFor := func(ccy string) *float64 {
		if ccy == "" {
			return nil
		}
		if direct := asFloatPtr(mapGet(fxPrices, ccy)); direct != nil && *direct > 0 {
			return direct
		}
		switch ccy {
		case "USDT":
			if p := asFloatPtr(mapGet(fxMap, "usdtUsd")); p != nil {
				return p
			}
			return floatPtr(1.0)
		case "USDC":
			if p := asFloatPtr(mapGet(fxMap, "usdcUsd")); p != nil {
				return p
			}
			return floatPtr(1.0)
		case "OKSOL":
			return asFloatPtr(mapGet(fxPrices, "SOL"))
		}
		return nil
	}

	holdings := []spotHoldingItem{}
	dustCount := 0

	// 1) Non-stablecoin spot holdings inside Trading account.
	for _, item := range asSlice(nestedGet(snapshot, "balanceRaw", "trading", "details")) {
		row := asMap(item)
		ccy := strings.ToUpper(strings.TrimSpace(asString(mapGet(row, "ccy"))))
		if ccy == "" || ccy == "USDT" || ccy == "USDC" {
			continue
		}
		bal := firstFloatPtr(asFloatPtr(mapGet(row, "eq")), asFloatPtr(mapGet(row, "cashBal")))
		if bal == nil || *bal <= 0 {
			continue
		}
		availBal := floatOrZero(firstFloatPtr(asFloatPtr(mapGet(row, "availEq")), asFloatPtr(mapGet(row, "availBal"))))
		frozenPtr := asFloatPtr(mapGet(row, "frozenBal"))
		frozenBal := math.Max(0, *bal-availBal)
		if frozenPtr != nil {
			frozenBal = *frozenPtr
		}
		usdPx := priceUsdFor(ccy)
		usdVal := asFloatPtr(mapGet(row, "eqUsd"))
		if usdVal == nil && usdPx != nil {
			usdVal = floatPtr(cleanFloat((*bal) * (*usdPx)))
		}
		if usdVal != nil && *usdVal < 0.01 && *bal < 0.0001 {
			dustCount++
			continue
		}
		holdings = append(holdings, spotHoldingItem{
			Ccy:       ccy,
			Account:   "TRADING",
			Kind:      "SPOT",
			Bal:       cleanFloat(*bal),
			AvailBal:  cleanFloat(availBal),
			FrozenBal: cleanFloat(frozenBal),
			UsdPx:     cleanFloatPtr(usdPx),
			UsdValue:  cleanFloatPtr(usdVal),
			Note:      "交易账户现货持仓",
		})
	}

	// 2) Funding account holdings (when present in snapshot).
	fundingSec := asMap(mapGet(fundingSnapshot, "funding"))
	fundingAvail := asBool(mapGet(fundingSec, "available"))
	var fundingTotalUsd *float64
	if fundingAvail {
		zero := 0.0
		fundingTotalUsd = &zero
	}
	for _, item := range asSlice(mapGet(fundingSec, "details")) {
		row := asMap(item)
		ccy := strings.ToUpper(strings.TrimSpace(asString(mapGet(row, "ccy"))))
		bal := asFloatPtr(mapGet(row, "bal"))
		if ccy == "" || bal == nil || *bal <= 0 {
			continue
		}
		availBal := floatOrZero(asFloatPtr(mapGet(row, "availBal")))
		frozenPtr := asFloatPtr(mapGet(row, "frozenBal"))
		frozenBal := math.Max(0, *bal-availBal)
		if frozenPtr != nil {
			frozenBal = *frozenPtr
		}
		usdPx := priceUsdFor(ccy)
		var usdVal *float64
		if usdPx != nil {
			usdVal = floatPtr(cleanFloat((*bal) * (*usdPx)))
		}
		if usdVal != nil && fundingTotalUsd != nil {
			*fundingTotalUsd = cleanFloat(*fundingTotalUsd + *usdVal)
		}
		if usdVal != nil && *usdVal < 0.01 && *bal < 0.0001 {
			dustCount++
			continue
		}
		staking := isStakingAsset(ccy)
		kind := "FUNDING_SPOT"
		note := "资金账户余额（独立于交易保证金）"
		if staking {
			kind = "STAKING_SPOT"
			note = "独立长期质押持仓（不计入合约风控与 TWR 净值）"
		}
		holdings = append(holdings, spotHoldingItem{
			Ccy:       ccy,
			Account:   "FUNDING",
			Kind:      kind,
			Bal:       cleanFloat(*bal),
			AvailBal:  cleanFloat(availBal),
			FrozenBal: cleanFloat(frozenBal),
			UsdPx:     cleanFloatPtr(usdPx),
			UsdValue:  cleanFloatPtr(usdVal),
			Note:      note,
		})
	}

	sort.Slice(holdings, func(i, j int) bool {
		vi := -1.0
		if holdings[i].UsdValue != nil {
			vi = *holdings[i].UsdValue
		}
		vj := -1.0
		if holdings[j].UsdValue != nil {
			vj = *holdings[j].UsdValue
		}
		return vi > vj
	})

	valuationTotalUsd := asFloatPtr(nestedGet(fundingSnapshot, "valuation", "totalBal"))
	combinedTotalUsd := valuationTotalUsd
	if combinedTotalUsd == nil && tradingTotalEqUsd != nil && fundingTotalUsd != nil {
		combinedTotalUsd = floatPtr(cleanFloat(*tradingTotalEqUsd + *fundingTotalUsd))
	}
	for i := range holdings {
		if combinedTotalUsd != nil && *combinedTotalUsd > 0 && holdings[i].UsdValue != nil {
			holdings[i].WeightSubAccountPct = floatPtr(cleanFloat(100.0 * (*holdings[i].UsdValue) / (*combinedTotalUsd)))
		}
	}

	fetchedAt := firstInt64Ptr(
		asTimeMsPtr(nestedGet(fundingSnapshot, "meta", "requestedAt")),
		asTimeMsPtr(mapGet(fundingSnapshot, "fetchedAtMs")),
	)
	var errPtr *string
	if errStr := asString(mapGet(fundingSnapshot, "error")); errStr != "" {
		errPtr = strPtr(errStr)
	}
	status := "UNAVAILABLE"
	if fundingAvail {
		status = "OK"
	} else if errPtr != nil {
		status = "ERROR"
	}

	return spotHoldingsView{
		Available:         fundingAvail,
		FetchedAt:         fetchedAt,
		Status:            status,
		Error:             errPtr,
		TradingEqUsd:      cleanFloatPtr(tradingTotalEqUsd),
		FundingTotalUsd:   cleanFloatPtr(fundingTotalUsd),
		ValuationTotalUsd: cleanFloatPtr(valuationTotalUsd),
		CombinedTotalUsd:  cleanFloatPtr(combinedTotalUsd),
		DustCount:         dustCount,
		Holdings:          holdings,
	}
}

func isStakingAsset(ccy string) bool {
	switch strings.ToUpper(ccy) {
	case "OKSOL", "BNSOL", "STETH", "JITOSOL", "WSTETH", "WBETH":
		return true
	}
	return false
}

// buildChartHistory ports dashboard/server.mjs chartData() 1-for-1, including internal
// Trading <-> Funding capital-transfer detection and smooth sleeve interpolation.
func buildChartHistory(
	historyRows []map[string]any,
	ledger map[string]any,
	snapshot map[string]any,
	account dashboardAccount,
	nav dashboardNav,
	spot spotHoldingsView,
	pilotActive bool,
	nowMs int64,
) []historyPoint {
	byTime := make(map[int64]*historyPoint, len(historyRows)+64)
	upsert := func(tsPtr *int64, eq, uNav, dd *float64) {
		if tsPtr == nil {
			return
		}
		ts := *tsPtr
		pt, exists := byTime[ts]
		if !exists {
			pt = &historyPoint{Ts: ts}
			byTime[ts] = pt
		}
		if eq != nil {
			pt.TotalEqUsd = cleanFloatPtr(eq)
		}
		if uNav != nil {
			pt.UnitNav = cleanFloatPtr(uNav)
		}
		if dd != nil {
			pt.DdPct = cleanFloatPtr(dd)
		}
	}

	addRow := func(row map[string]any) {
		if row == nil {
			return
		}
		ts := firstInt64Ptr(
			asTimeMsPtr(row["ts"]),
			asTimeMsPtr(row["asOf"]),
			asTimeMsPtr(row["updatedAt"]),
			asTimeMsPtr(row["loggedAtMs"]),
		)
		upsert(ts, asFloatPtr(row["totalEqUsd"]), asFloatPtr(row["unitNav"]), asFloatPtr(row["ddPct"]))
	}

	for _, r := range historyRows {
		addRow(r)
	}
	for _, item := range asSlice(mapGet(ledger, "history")) {
		addRow(asMap(item))
	}
	if snapshot != nil {
		snapTs := firstInt64Ptr(asTimeMsPtr(snapshot["asOf"]), asTimeMsPtr(snapshot["writtenAtMs"]))
		snapNav := buildNavData(nil, asMap(snapshot["capitalSnapshot"]), false, contracts.AccountState{})
		upsert(snapTs, account.TotalEqUsd, snapNav.UnitNav, snapNav.DdPct)
	}
	if ledger != nil {
		ledTs := firstInt64Ptr(
			asTimeMsPtr(ledger["updatedAt"]),
			asTimeMsPtr(ledger["asOf"]),
			asTimeMsPtr(ledger["lastTs"]),
			asTimeMsPtr(ledger["lastSnapshotTs"]),
		)
		upsert(ledTs, asFloatPtr(ledger["lastTotalEqUsd"]), nav.UnitNav, nav.DdPct)
	}
	if pilotActive && account.TotalEqUsd != nil && *account.TotalEqUsd > 0 {
		upsert(&nowMs, account.TotalEqUsd, nav.UnitNav, nav.DdPct)
	}

	sorted := make([]historyPoint, 0, len(byTime))
	for _, pt := range byTime {
		sorted = append(sorted, *pt)
	}
	sort.Slice(sorted, func(i, j int) bool { return sorted[i].Ts < sorted[j].Ts })
	if len(sorted) == 0 {
		return sorted
	}

	residualFundingUsd := 0.0
	if spot.CombinedTotalUsd != nil && account.TotalEqUsd != nil {
		residualFundingUsd = math.Max(0, *spot.CombinedTotalUsd-*account.TotalEqUsd)
	}

	type transferEvent struct {
		idx  int
		ts   int64
		diff float64
	}
	var transfers []transferEvent
	for i := 1; i < len(sorted); i++ {
		prev, cur := sorted[i-1], sorted[i]
		if prev.TotalEqUsd == nil || cur.TotalEqUsd == nil {
			continue
		}
		diff := *cur.TotalEqUsd - *prev.TotalEqUsd
		if math.Abs(diff) < 25.0 {
			continue
		}
		navFlat := prev.UnitNav != nil && cur.UnitNav != nil && *prev.UnitNav > 0 && *cur.UnitNav > 0 &&
			math.Abs(*cur.UnitNav-*prev.UnitNav)/(*prev.UnitNav) < 0.005
		if !navFlat {
			continue
		}
		transfers = append(transfers, transferEvent{idx: i, ts: cur.Ts, diff: diff})
	}

	type openOut struct {
		idx    int
		ts     int64
		amount float64
	}
	sleeveAdd := make([]float64, len(sorted))
	var openOuts []openOut
	lastClosedInIdx := -1
	for _, tr := range transfers {
		if tr.diff < 0 {
			openOuts = append(openOuts, openOut{idx: tr.idx, ts: tr.ts, amount: -tr.diff})
		} else if tr.diff > 0 && len(openOuts) > 0 {
			out := openOuts[0]
			openOuts = openOuts[1:]
			lastClosedInIdx = tr.idx
			isLastOpen := len(openOuts) == 0
			endFundingVal := tr.diff
			if isLastOpen {
				endFundingVal += residualFundingUsd
			}
			span := math.Max(1.0, float64(tr.ts-out.ts))
			for j := out.idx; j < tr.idx; j++ {
				w := math.Max(0, math.Min(1, float64(sorted[j].Ts-out.ts)/span))
				sleeveAdd[j] += out.amount + (endFundingVal-out.amount)*w
			}
		}
	}
	if len(openOuts) > 0 {
		totalOpenOut := 0.0
		for _, o := range openOuts {
			totalOpenOut += o.amount
		}
		scale := 1.0
		if totalOpenOut > 0 && residualFundingUsd > 0 {
			scale = residualFundingUsd / totalOpenOut
		}
		endTs := sorted[len(sorted)-1].Ts
		for _, out := range openOuts {
			targetNow := out.amount * scale
			span := math.Max(1.0, float64(endTs-out.ts))
			for j := out.idx; j < len(sorted); j++ {
				w := math.Max(0, math.Min(1, float64(sorted[j].Ts-out.ts)/span))
				sleeveAdd[j] += out.amount + (targetNow-out.amount)*w
			}
		}
	} else if residualFundingUsd > 0 && lastClosedInIdx >= 0 {
		for j := lastClosedInIdx; j < len(sorted); j++ {
			sleeveAdd[j] += residualFundingUsd
		}
	}

	for i := range sorted {
		if sorted[i].TotalEqUsd != nil {
			sorted[i].CombinedEqUsd = floatPtr(cleanFloat(*sorted[i].TotalEqUsd + sleeveAdd[i]))
		}
	}
	if spot.CombinedTotalUsd != nil {
		sorted[len(sorted)-1].CombinedEqUsd = cleanFloatPtr(spot.CombinedTotalUsd)
	}
	return sorted
}

func buildPositionsFromSnapshot(snapshot map[string]any, theses map[string]any) []dashboardPosition {
	out := []dashboardPosition{}
	algoOrders := asSlice(mapGet(snapshot, "algoOrders"))
	openOrders := asSlice(mapGet(snapshot, "openOrders"))
	activePerps := asMap(mapGet(theses, "activePerps"))
	activeOpts := asMap(mapGet(theses, "activeOptions"))

	type groupSpec struct {
		kind string
		rows []any
	}
	groups := []groupSpec{
		{kind: "PERP", rows: asSlice(mapGet(snapshot, "swapPositions"))},
		{kind: "OPTION", rows: asSlice(mapGet(snapshot, "optionPositions"))},
	}

	for _, g := range groups {
		for _, item := range g.rows {
			p := asMap(item)
			posVal := asFloatPtr(mapGet(p, "pos"))
			if posVal == nil || *posVal == 0 {
				continue
			}
			instId := asString(mapGet(p, "instId"))
			side := "LONG"
			if *posVal < 0 {
				side = "SHORT"
			}

			stops := []stopOrderView{}
			for _, aoItem := range algoOrders {
				ao := asMap(aoItem)
				if asString(mapGet(ao, "instId")) != instId {
					continue
				}
				trig := asFloatPtr(mapGet(ao, "slTriggerPx"))
				if trig == nil || *trig <= 0 {
					continue
				}
				stops = append(stops, stopOrderView{
					TriggerPx:     cleanFloatPtr(trig),
					TriggerBasis:  optStrPtr(asString(mapGet(ao, "slTriggerPxType"))),
					State:         optStrPtr(asString(mapGet(ao, "state"))),
					Side:          optStrPtr(asString(mapGet(ao, "side"))),
					Size:          mapGet(ao, "sz"),
					CloseFraction: mapGet(ao, "closeFraction"),
				})
			}

			tps := []tpOrderView{}
			for _, ooItem := range openOrders {
				oo := asMap(ooItem)
				if asString(mapGet(oo, "instId")) != instId {
					continue
				}
				if !strings.EqualFold(asString(mapGet(oo, "reduceOnly")), "true") && !asBool(mapGet(oo, "reduceOnly")) {
					continue
				}
				tps = append(tps, tpOrderView{
					Px: mapGet(oo, "px"),
					Sz: mapGet(oo, "sz"),
				})
			}

			var thesisMap map[string]any
			if g.kind == "OPTION" {
				thesisMap = asMap(mapGet(activeOpts, instId))
			} else {
				thesisMap = asMap(mapGet(activePerps, instId))
			}
			var uplRatioPct *float64
			if r := asFloatPtr(mapGet(p, "uplRatio")); r != nil {
				uplRatioPct = floatPtr(cleanFloat((*r) * 100.0))
			}

			ccy := firstNonEmpty(asString(mapGet(p, "ccy")), asString(mapGet(p, "settleCcy")))
			markPx := firstFloatPtr(asFloatPtr(mapGet(p, "markPx")), asFloatPtr(mapGet(p, "last")))

			out = append(out, dashboardPosition{
				Kind:        g.kind,
				InstId:      instId,
				Side:        side,
				Sz:          cleanFloat(math.Abs(*posVal)),
				Lever:       cleanFloatPtr(asFloatPtr(mapGet(p, "lever"))),
				AvgPx:       cleanFloatPtr(asFloatPtr(mapGet(p, "avgPx"))),
				MarkPx:      cleanFloatPtr(markPx),
				Ccy:         optStrPtr(ccy),
				Margin:      cleanFloatPtr(asFloatPtr(mapGet(p, "margin"))),
				MarginUsd:   cleanFloatPtr(asFloatPtr(mapGet(p, "marginUsd"))),
				NotionalUsd: cleanFloatPtr(asFloatPtr(mapGet(p, "notionalUsd"))),
				Upl:         cleanFloatPtr(asFloatPtr(mapGet(p, "upl"))),
				UplUsd:      cleanFloatPtr(asFloatPtr(mapGet(p, "uplUsd"))),
				UplRatioPct: uplRatioPct,
				StopOrders:  stops,
				TpOrders:    tps,
				LiqPx:       cleanFloatPtr(asFloatPtr(mapGet(p, "liqPx"))),
				Thesis:      optStrPtr(asString(mapGet(thesisMap, "thesis"))),
			})
		}
	}
	return out
}

func buildPositionsFromV9(
	tracked []contracts.TrackedPosition,
	snapshot map[string]any,
	theses map[string]any,
	defaultProfile string,
) []dashboardPosition {
	out := make([]dashboardPosition, 0, len(tracked))
	activePerps := asMap(mapGet(theses, "activePerps"))
	openOrders := asSlice(mapGet(snapshot, "openOrders"))

	for _, tp := range tracked {
		if tp.Contracts <= 0 {
			continue
		}
		isLong := !strings.EqualFold(tp.Side, "short")
		sideLabel := "LONG"
		closeSide := "sell"
		if !isLong {
			sideLabel = "SHORT"
			closeSide = "buy"
		}

		ctVal := instCtVal(tp.InstId)
		px := tp.MarkPx
		if px <= 0 {
			px = tp.EntryPx
		}
		notionalUsd := tp.Contracts * ctVal * px
		marginUsd := tp.MarginUsd
		if marginUsd <= 0 && tp.Leverage > 0 {
			marginUsd = notionalUsd / float64(tp.Leverage)
		}
		var uplRatioPct *float64
		if marginUsd > 0 {
			uplRatioPct = floatPtr(cleanFloat(100.0 * tp.UplUsd / marginUsd))
		}

		stops := []stopOrderView{}
		if tp.CurrentSlPx > 0 {
			cov := tp.SlCoveredContracts
			if cov <= 0 {
				cov = tp.Contracts
			}
			stops = append(stops, stopOrderView{
				TriggerPx:     floatPtr(cleanFloat(tp.CurrentSlPx)),
				TriggerBasis:  strPtr("mark"),
				State:         strPtr("live"),
				Side:          strPtr(closeSide),
				Size:          strconv.FormatFloat(cleanFloat(cov), 'f', -1, 64),
				CloseFraction: nil,
			})
		}

		tps := []tpOrderView{}
		if tp.CurrentTpPx != nil && *tp.CurrentTpPx > 0 {
			tps = append(tps, tpOrderView{
				Px: strconv.FormatFloat(cleanFloat(*tp.CurrentTpPx), 'f', -1, 64),
				Sz: strconv.FormatFloat(cleanFloat(tp.Contracts), 'f', -1, 64),
			})
		}
		for _, ooItem := range openOrders {
			oo := asMap(ooItem)
			if asString(mapGet(oo, "instId")) == tp.InstId &&
				(strings.EqualFold(asString(mapGet(oo, "reduceOnly")), "true") || asBool(mapGet(oo, "reduceOnly"))) {
				tps = append(tps, tpOrderView{Px: mapGet(oo, "px"), Sz: mapGet(oo, "sz")})
			}
		}

		curR, mfeR, _ := computeOriginalR(tp)
		profile := tp.Profile
		if profile == "" {
			profile = defaultProfile
		}
		reason := strings.TrimSpace(tp.EntryReason)
		if reason == "" {
			reason = strings.TrimSpace(asString(mapGet(asMap(mapGet(activePerps, tp.InstId)), "thesis")))
		}
		thesisLine := fmt.Sprintf("[%s] %+.2fR (MFE %+.2fR)", profile, curR, mfeR)
		if reason != "" {
			thesisLine += " · " + reason
		}

		var levPtr *float64
		if tp.Leverage > 0 {
			levPtr = floatPtr(float64(tp.Leverage))
		}
		var liqPtr *float64
		if tp.LiqPx > 0 {
			liqPtr = floatPtr(cleanFloat(tp.LiqPx))
		}

		out = append(out, dashboardPosition{
			Kind:        "PERP",
			InstId:      tp.InstId,
			Side:        sideLabel,
			Sz:          cleanFloat(tp.Contracts),
			Lever:       levPtr,
			AvgPx:       floatPtr(cleanFloat(tp.EntryPx)),
			MarkPx:      floatPtr(cleanFloat(px)),
			Ccy:         strPtr("USDT"),
			Margin:      floatPtr(cleanFloat(marginUsd)),
			MarginUsd:   floatPtr(cleanFloat(marginUsd)),
			NotionalUsd: floatPtr(cleanFloat(notionalUsd)),
			Upl:         floatPtr(cleanFloat(tp.UplUsd)),
			UplUsd:      floatPtr(cleanFloat(tp.UplUsd)),
			UplRatioPct: uplRatioPct,
			StopOrders:  stops,
			TpOrders:    tps,
			LiqPx:       liqPtr,
			Thesis:      strPtr(thesisLine),
		})
	}
	return out
}

func computeTradeStats(closedTradesAny any) *tradeStatsView {
	rows, ok := closedTradesAny.([]any)
	if !ok {
		return nil
	}
	type parsedTrade struct {
		pnl float64
		ccy string
	}
	parsed := make([]parsedTrade, 0, len(rows))
	for _, item := range rows {
		t := asMap(item)
		if t == nil {
			continue
		}
		pnlUsd := asFloatPtr(t["realizedPnlUsd"])
		pnl := firstFloatPtr(pnlUsd, asFloatPtr(t["realizedPnl"]), asFloatPtr(t["pnl"]))
		if pnl == nil {
			continue
		}
		ccy := firstNonEmpty(asString(t["ccy"]), asString(t["settleCcy"]))
		if pnlUsd != nil {
			ccy = "USD"
		}
		parsed = append(parsed, parsedTrade{pnl: *pnl, ccy: ccy})
	}

	wins, losses := 0, 0
	grossGain, grossLoss := 0.0, 0.0
	firstCcy := ""
	comparable := false
	if len(parsed) > 0 && parsed[0].ccy != "" {
		firstCcy = parsed[0].ccy
		comparable = true
	}
	for _, pt := range parsed {
		if comparable && pt.ccy != firstCcy {
			comparable = false
		}
		if pt.pnl > 0 {
			wins++
			grossGain += pt.pnl
		} else if pt.pnl < 0 {
			losses++
			grossLoss += -pt.pnl
		}
	}
	breakevens := len(parsed) - wins - losses
	var pf *float64
	if comparable && grossLoss > 0 {
		pf = floatPtr(cleanFloat(grossGain / grossLoss))
	}
	var wr *float64
	if wins+losses > 0 {
		wr = floatPtr(cleanFloat(100.0 * float64(wins) / float64(wins+losses)))
	}
	return &tradeStatsView{
		Wins:         wins,
		Losses:       losses,
		Breakevens:   breakevens,
		ProfitFactor: pf,
		WinRatePct:   wr,
	}
}

func buildShadowSummary(ledger map[string]any, nowMs int64) any {
	if ledger == nil {
		return nil
	}
	reg := asMap(ledger["preregEnvelope"])
	effStart := asString(ledger["effectiveStartIso"])
	preregAt := asString(ledger["preregisteredAt"])
	valid := reg != nil && effStart != "" && preregAt != "" &&
		asString(reg["effectiveStartIso"]) == effStart &&
		asString(reg["preregisteredAt"]) == preregAt

	queueSummary := func(kind string, clock string, armIds []string) any {
		q := asMap(ledger[kind+"Queue"])
		if q == nil {
			return nil
		}
		endIso := asString(q["endExclusiveIso"])
		clockVerified := valid && endIso != "" && endIso == asString(reg[kind+"EndExclusiveIso"])
		var endMs *int64
		if clockVerified {
			endMs = asTimeMsPtr(endIso)
		}
		matured := endMs != nil && nowMs >= *endMs
		status := "UNVERIFIED_CLOCK"
		if endMs != nil {
			if matured {
				status = "MATURED"
			} else {
				status = "OBSERVING"
			}
		}

		armsMap := asMap(q["arms"])
		qClosed, hasQClosed := q["closedTrades"].([]any)
		closedByArm := make(map[string]any, len(armIds))
		for _, id := range armIds {
			arm := asMap(mapGet(armsMap, id))
			if trades, ok := mapGet(arm, "closedTrades").([]any); ok {
				closedByArm[id] = len(trades)
			} else if hasQClosed {
				cnt := 0
				for _, item := range qClosed {
					tm := asMap(item)
					if firstNonEmpty(asString(mapGet(tm, "armId")), asString(mapGet(tm, "arm"))) == id {
						cnt++
					}
				}
				closedByArm[id] = cnt
			} else {
				closedByArm[id] = nil
			}
		}

		var dailyCount any
		if logs, ok := q["dailyLogs"].([]any); ok {
			dailyCount = len(logs)
		}
		var endIsoOut any
		if clockVerified {
			endIsoOut = endIso
		}
		view := map[string]any{
			"status":            status,
			"matured":           matured,
			"clock":             clock,
			"endExclusiveIso":   endIsoOut,
			"dailySampleCount":  dailyCount,
			"closedTradesByArm": closedByArm,
		}
		if matured {
			term := make(map[string]any, len(armIds))
			for _, id := range armIds {
				arm := asMap(mapGet(armsMap, id))
				term[id] = map[string]any{
					"equityUsd": cleanFloatPtr(asFloatPtr(mapGet(arm, "equityUsd"))),
					"unitNav":   cleanFloatPtr(asFloatPtr(mapGet(arm, "unitNav"))),
					"netPnlUsd": cleanFloatPtr(asFloatPtr(mapGet(arm, "netPnlUsd"))),
				}
			}
			view["terminalPerformance"] = term
		}
		return view
	}

	var preregOut, startOut any
	if valid {
		preregOut = preregAt
		startOut = effStart
	}
	return map[string]any{
		"preregisteredAt":   preregOut,
		"effectiveStartIso": startOut,
		"perpQueue":         queueSummary("perp", "20:00Z", []string{"championMirror", "p1aChallenger", "constantScaleControl"}),
		"optionQueue":       queueSummary("option", "00/04/08/12/16/20Z", []string{"v0Baseline", "v1Challenger"}),
	}
}

func enrichIntel(baseIntel map[string]any, v9StateDir string, scanResp *contracts.KernelScanResponse) any {
	out := make(map[string]any)
	for k, v := range baseIntel {
		out[k] = v
	}

	// Overlay fresher Fear & Greed from V9 live_market.json when present.
	if rawMkt, err := os.ReadFile(filepath.Join(v9StateDir, "live_market.json")); err == nil {
		var mkt contracts.LiveMarketFile
		if json.Unmarshal(rawMkt, &mkt) == nil && mkt.Intel.FearGreed > 0 {
			fgObj, _ := asMap(out["fearGreed"]), true
			newFg := map[string]any{"value": cleanFloat(mkt.Intel.FearGreed)}
			if fgObj != nil {
				for k, v := range fgObj {
					newFg[k] = v
				}
				newFg["value"] = cleanFloat(mkt.Intel.FearGreed)
			}
			out["fearGreed"] = newFg
		}
	}

	// Prepend live V9 Rust kernel regime & top candidate summary into intel.flags (rendered by index.html:742).
	if scanResp != nil && scanResp.GlobalRegime != "" {
		summary := fmt.Sprintf("V9 Kernel (%dµs) · %s · US %s", scanResp.ElapsedUs, scanResp.GlobalRegime, scanResp.SessionUs)
		if len(scanResp.Candidates) > 0 {
			top := scanResp.Candidates[0]
			summary += fmt.Sprintf(" · Top %s %s %.1f", strings.TrimSuffix(top.InstId, "-USDT-SWAP"), strings.ToUpper(top.Side), cleanFloat(top.Readiness))
		}
		flags := []any{summary}
		for _, existing := range asSlice(out["flags"]) {
			flags = append(flags, existing)
		}
		out["flags"] = flags
	}

	if len(out) == 0 {
		return nil
	}
	return out
}

func inspectHeartbeat(record map[string]any, nowMs int64) (string, *int64) {
	if record == nil {
		return "MISSING_HEARTBEAT", nil
	}
	var stamps []int64
	for _, field := range []string{"ts", "iso"} {
		v, ok := record[field]
		if !ok || v == nil {
			continue
		}
		ms := asStrictHeartbeatMs(v)
		if ms == nil || *ms < 0 {
			return "INVALID_HEARTBEAT", nil
		}
		stamps = append(stamps, *ms)
	}
	if len(stamps) == 0 {
		return "INVALID_HEARTBEAT", nil
	}
	minTs := stamps[0]
	for _, ms := range stamps {
		if ms > nowMs {
			return "FUTURE_HEARTBEAT", nil
		}
		if ms < minTs {
			minTs = ms
		}
	}
	if nowMs-minTs > heartbeatIntervalMs {
		return "STALE_HEARTBEAT", &minTs
	}
	return "OK", &minTs
}

func asStrictHeartbeatMs(v any) *int64 {
	switch val := v.(type) {
	case float64:
		if math.IsNaN(val) || math.IsInf(val, 0) || math.Trunc(val) != val {
			return nil
		}
		n := int64(val)
		return &n
	case int64:
		return &val
	case string:
		s := strings.TrimSpace(val)
		if s == "" {
			return nil
		}
		allDigits := true
		for i := 0; i < len(s); i++ {
			if s[i] < '0' || s[i] > '9' {
				allDigits = false
				break
			}
		}
		if allDigits {
			n, err := strconv.ParseInt(s, 10, 64)
			if err != nil {
				return nil
			}
			return &n
		}
		if t, err := time.Parse(time.RFC3339Nano, s); err == nil {
			ms := t.UnixMilli()
			return &ms
		}
	}
	return nil
}

// ---------------------------------------------------------------------------
// File Readers & Disk Fallbacks
// ---------------------------------------------------------------------------

func readLiveSnapshotFromDisk(filePath string, nowMs int64) (snap map[string]any, code string, ok bool, stale bool, ageMs *int64) {
	raw, err := os.ReadFile(filePath)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, "MISSING_SNAPSHOT", false, false, nil
		}
		return nil, "SNAPSHOT_READ_ERROR", false, false, nil
	}
	var m map[string]any
	if err := json.Unmarshal(raw, &m); err != nil || m == nil {
		return nil, "CORRUPT_SNAPSHOT", false, false, nil
	}
	asOfMs := asTimeMsPtr(m["asOf"])
	if asOfMs == nil {
		return nil, "CORRUPT_SNAPSHOT", false, false, nil
	}
	age := nowMs - *asOfMs
	writtenMs := asTimeMsPtr(m["writtenAtMs"])
	if age < 0 || (writtenMs != nil && *writtenMs > nowMs) {
		return nil, "FUTURE_SNAPSHOT", false, false, nil
	}
	isStale := age > snapshotMaxAgeMs
	if isStale {
		return m, "STALE_SNAPSHOT", false, true, &age
	}
	return m, "OK", true, false, &age
}

func readOptionalMap(dir, file string, onErr func(string)) map[string]any {
	raw, err := os.ReadFile(filepath.Join(dir, file))
	if err != nil {
		if !os.IsNotExist(err) && onErr != nil {
			onErr(fmt.Sprintf("%s: READ_ERROR", file))
		}
		return nil
	}
	var m map[string]any
	if err := json.Unmarshal(raw, &m); err != nil {
		if onErr != nil {
			onErr(fmt.Sprintf("%s: INVALID_DATA", file))
		}
		return nil
	}
	return m
}

func readOptionalAny(dir, file string, onErr func(string)) any {
	raw, err := os.ReadFile(filepath.Join(dir, file))
	if err != nil {
		if !os.IsNotExist(err) && onErr != nil {
			onErr(fmt.Sprintf("%s: READ_ERROR", file))
		}
		return nil
	}
	var out any
	if err := json.Unmarshal(raw, &out); err != nil {
		if onErr != nil {
			onErr(fmt.Sprintf("%s: INVALID_DATA", file))
		}
		return nil
	}
	return out
}

func readEquityHistoryJsonl(filePath string, onErr func(string)) []map[string]any {
	f, err := os.Open(filePath)
	if err != nil {
		if !os.IsNotExist(err) && onErr != nil {
			onErr("equity_history.jsonl: READ_ERROR")
		}
		return nil
	}
	defer f.Close()

	var rows []map[string]any
	sc := bufio.NewScanner(f)
	sc.Buffer(make([]byte, 0, 64*1024), 2*1024*1024)
	for sc.Scan() {
		line := bytes.TrimSpace(sc.Bytes())
		if len(line) == 0 {
			continue
		}
		var m map[string]any
		if err := json.Unmarshal(line, &m); err != nil {
			if onErr != nil {
				onErr("equity_history.jsonl: INVALID_ROW")
			}
			continue
		}
		rows = append(rows, m)
	}
	return rows
}

func readV9TradesJsonl(filePath string) []any {
	f, err := os.Open(filePath)
	if err != nil {
		return nil
	}
	defer f.Close()

	var rows []any
	sc := bufio.NewScanner(f)
	sc.Buffer(make([]byte, 0, 64*1024), 2*1024*1024)
	for sc.Scan() {
		line := bytes.TrimSpace(sc.Bytes())
		if len(line) == 0 {
			continue
		}
		var m map[string]any
		if json.Unmarshal(line, &m) == nil && m != nil {
			rows = append(rows, m)
		}
	}
	return rows
}

func (s *Server) fallbackAccountStateFromDisk() contracts.AccountState {
	legacyStateDir := s.resolvePath(s.pathOrDefault(func(c *contracts.V9Config) string { return c.Paths.LegacyStateDir }, "state"))
	acct := contracts.AccountState{
		InFlightOpenSymbols: []string{},
	}
	if _, err := os.Stat(filepath.Join(legacyStateDir, "KILL_SWITCH")); err == nil {
		acct.KillSwitch = true
	}
	if _, err := os.Stat(filepath.Join(legacyStateDir, "PAUSE_ENTRIES")); err == nil {
		acct.PauseEntries = true
	}
	if nav := readOptionalMap(legacyStateDir, "nav_ledger.json", nil); nav != nil {
		acct.UnitNav = floatOrZero(asFloatPtr(nav["unitNav"]))
		acct.PeakUnitNav = floatOrZero(asFloatPtr(nav["peakUnitNav"]))
		acct.TwrDdPct = floatOrZero(asFloatPtr(nav["ddPct"]))
		acct.TotalEqUsd = floatOrZero(asFloatPtr(nav["lastTotalEqUsd"]))
	}
	if snap := readOptionalMap(legacyStateDir, "live_snapshot.json", nil); snap != nil {
		if eq := firstFloatPtr(
			asFloatPtr(nestedGet(snap, "capitalSnapshot", "totalEqUsd")),
			asFloatPtr(nestedGet(snap, "balanceRaw", "trading", "totalEq")),
		); eq != nil && *eq > 0 {
			acct.TotalEqUsd = *eq
		}
		if av := asFloatPtr(nestedGet(snap, "capitalSnapshot", "availByCcy", "USDT", "availEq")); av != nil {
			acct.AvailUsdtUsd = *av
		}
	}
	return acct
}

func (s *Server) readTrackedPositionsFromDisk() []contracts.TrackedPosition {
	posPath := s.resolvePath(s.pathOrDefault(func(c *contracts.V9Config) string { return c.Paths.PositionsPath }, "state/v9/positions.json"))
	raw, err := os.ReadFile(posPath)
	if err != nil {
		return nil
	}
	var list []contracts.TrackedPosition
	if json.Unmarshal(raw, &list) == nil {
		return list
	}
	var wrapped struct {
		Positions []contracts.TrackedPosition `json:"positions"`
	}
	if json.Unmarshal(raw, &wrapped) == nil {
		return wrapped.Positions
	}
	return nil
}

func (s *Server) resolveActiveGenomeID(v9StateDir string, paramsMap map[string]any) *string {
	genomePath := s.resolvePath(s.pathOrDefault(func(c *contracts.V9Config) string { return c.Paths.ActiveGenomePath }, filepath.Join(v9StateDir, "active_genome.json")))
	if raw, err := os.ReadFile(genomePath); err == nil {
		var g map[string]any
		if json.Unmarshal(raw, &g) == nil {
			if id := firstNonEmpty(asString(g["genomeId"]), asString(g["genome_id"]), asString(g["id"])); id != "" {
				return strPtr(id)
			}
		}
	}
	if id := asString(mapGet(paramsMap, "genomeId")); id != "" {
		return strPtr(id)
	}
	if s.pilot != nil {
		return strPtr("v9.0_MultiHorizon_Adaptive")
	}
	return nil
}

// ---------------------------------------------------------------------------
// Config, Sanitization & Conversion Utilities
// ---------------------------------------------------------------------------

func (s *Server) pathOrDefault(get func(*contracts.V9Config) string, def string) string {
	if s.cfg != nil {
		if v := strings.TrimSpace(get(s.cfg)); v != "" {
			return v
		}
	}
	return def
}

func (s *Server) resolvePath(p string) string {
	if filepath.IsAbs(p) {
		return p
	}
	return filepath.Join(s.rootDir, p)
}

func (s *Server) defaultProfile() string {
	if s.cfg != nil && strings.TrimSpace(s.cfg.Trading.DefaultExitProfile) != "" {
		return s.cfg.Trading.DefaultExitProfile
	}
	return "SWING_HYBRID"
}

func (s *Server) cfgAccountLabel() string {
	if s.cfg != nil {
		return strings.TrimSpace(s.cfg.Account.Label)
	}
	return ""
}

func (s *Server) cfgAccountUID() string {
	if s.cfg != nil {
		return strings.TrimSpace(s.cfg.Account.UID)
	}
	return ""
}

func instCtVal(instId string) float64 {
	if v, ok := swapCtVal[instId]; ok && v > 0 {
		return v
	}
	return 1.0
}

func sanitizeAccountState(a *contracts.AccountState) {
	a.TotalEqUsd = cleanFloat(a.TotalEqUsd)
	a.AvailUsdtUsd = cleanFloat(a.AvailUsdtUsd)
	a.UnitNav = cleanFloat(a.UnitNav)
	a.PeakUnitNav = cleanFloat(a.PeakUnitNav)
	a.TwrDdPct = cleanFloat(a.TwrDdPct)
}

func sanitizeTrackedPosition(p *contracts.TrackedPosition) {
	p.Contracts = cleanFloat(p.Contracts)
	p.EntryPx = cleanFloat(p.EntryPx)
	p.MarkPx = cleanFloat(p.MarkPx)
	p.MarginUsd = cleanFloat(p.MarginUsd)
	p.LiqPx = cleanFloat(p.LiqPx)
	p.UplUsd = cleanFloat(p.UplUsd)
	p.CurrentSlPx = cleanFloat(p.CurrentSlPx)
	p.CurrentTpPx = cleanFloatPtr(p.CurrentTpPx)
	p.InitialRiskDistPx = cleanFloat(p.InitialRiskDistPx)
	p.BestPx = cleanFloat(p.BestPx)
	p.WorstPx = cleanFloat(p.WorstPx)
	p.SlCoveredContracts = cleanFloat(p.SlCoveredContracts)
	p.StallHoursLimit = cleanFloat(p.StallHoursLimit)
	p.CustomWakeAbovePx = cleanFloatPtr(p.CustomWakeAbovePx)
	p.CustomWakeBelowPx = cleanFloatPtr(p.CustomWakeBelowPx)
}

func sanitizeScanResponse(resp contracts.KernelScanResponse) contracts.KernelScanResponse {
	resp.OpenRiskPct = cleanFloat(resp.OpenRiskPct)
	resp.CryptoBetaLongPct = cleanFloat(resp.CryptoBetaLongPct)
	resp.CryptoBetaShortPct = cleanFloat(resp.CryptoBetaShortPct)

	if resp.ClusterRegimes == nil {
		resp.ClusterRegimes = map[string]string{}
	}
	weights := make(map[string]float64, len(resp.EffectiveWeights))
	for k, v := range resp.EffectiveWeights {
		weights[k] = cleanFloat(v)
	}
	resp.EffectiveWeights = weights

	exits := make([]contracts.ExitAction, len(resp.ExitActions))
	for i, ea := range resp.ExitActions {
		ea.TargetSlPx = cleanFloatPtr(ea.TargetSlPx)
		ea.CloseFraction = cleanFloatPtr(ea.CloseFraction)
		ea.CurR = cleanFloat(ea.CurR)
		ea.MfeR = cleanFloat(ea.MfeR)
		exits[i] = ea
	}
	resp.ExitActions = exits

	cands := make([]contracts.EntryCandidate, len(resp.Candidates))
	for i, c := range resp.Candidates {
		c.Readiness = cleanFloat(c.Readiness)
		c.CompositeForecast = cleanFloat(c.CompositeForecast)
		scores := make(map[string]float64, len(c.AlphaScores))
		for k, v := range c.AlphaScores {
			scores[k] = cleanFloat(v)
		}
		c.AlphaScores = scores
		sanitizeSizingPlan(&c.Sizing)
		cands[i] = c
	}
	resp.Candidates = cands

	if resp.OrderPlan != nil {
		planCopy := *resp.OrderPlan
		sanitizeSizingPlan(&planCopy)
		resp.OrderPlan = &planCopy
	}
	return resp
}

func sanitizeSizingPlan(sp *contracts.SizingPlan) {
	sp.Contracts = cleanFloat(sp.Contracts)
	sp.LimitPx = cleanFloat(sp.LimitPx)
	sp.SlPx = cleanFloat(sp.SlPx)
	sp.TpPx = cleanFloatPtr(sp.TpPx)
	sp.NotionalUsd = cleanFloat(sp.NotionalUsd)
	sp.MarginUsd = cleanFloat(sp.MarginUsd)
	sp.RiskUsd = cleanFloat(sp.RiskUsd)
	sp.RiskPct = cleanFloat(sp.RiskPct)
	sp.LiqPx = cleanFloat(sp.LiqPx)
	sp.LiqSafetyRatio = cleanFloat(sp.LiqSafetyRatio)
	sp.SpreadBps = cleanFloat(sp.SpreadBps)
	sp.SlippageBps = cleanFloat(sp.SlippageBps)
}

func cleanFloat(v float64) float64 {
	if math.IsNaN(v) || math.IsInf(v, 0) {
		return 0
	}
	return v
}

func cleanFloatPtr(p *float64) *float64 {
	if p == nil || math.IsNaN(*p) || math.IsInf(*p, 0) {
		return nil
	}
	v := *p
	return &v
}

func roundTo(v float64, decimals int) float64 {
	v = cleanFloat(v)
	pow := math.Pow10(decimals)
	return math.Round(v*pow) / pow
}

func floatPtr(v float64) *float64 { return &v }

func floatOrZero(p *float64) float64 {
	if p == nil || math.IsNaN(*p) || math.IsInf(*p, 0) {
		return 0
	}
	return *p
}

func float64ToInt64Ptr(v int64) *int64 { return &v }

func valueOrZero(p *int64) int64 {
	if p == nil {
		return 0
	}
	return *p
}

func strPtr(s string) *string { return &s }

func optStrPtr(s string) *string {
	if strings.TrimSpace(s) == "" {
		return nil
	}
	return &s
}

func firstNonEmpty(vals ...string) string {
	for _, s := range vals {
		if strings.TrimSpace(s) != "" {
			return s
		}
	}
	return ""
}

func firstFloatPtr(vals ...*float64) *float64 {
	for _, p := range vals {
		if p != nil && !math.IsNaN(*p) && !math.IsInf(*p, 0) {
			return p
		}
	}
	return nil
}

func firstInt64Ptr(vals ...*int64) *int64 {
	for _, p := range vals {
		if p != nil {
			return p
		}
	}
	return nil
}

func asMap(v any) map[string]any {
	if m, ok := v.(map[string]any); ok {
		return m
	}
	return nil
}

func asSlice(v any) []any {
	if s, ok := v.([]any); ok {
		return s
	}
	return nil
}

func mapGet(m map[string]any, key string) any {
	if m == nil {
		return nil
	}
	return m[key]
}

func nestedGet(m map[string]any, keys ...string) any {
	var cur any = m
	for _, k := range keys {
		cm, ok := cur.(map[string]any)
		if !ok || cm == nil {
			return nil
		}
		cur = cm[k]
	}
	return cur
}

func asString(v any) string {
	switch val := v.(type) {
	case string:
		return val
	case float64:
		if !math.IsNaN(val) && !math.IsInf(val, 0) {
			return strconv.FormatFloat(val, 'f', -1, 64)
		}
	case int64:
		return strconv.FormatInt(val, 10)
	case int:
		return strconv.Itoa(val)
	case bool:
		if val {
			return "true"
		}
		return "false"
	}
	return ""
}

func asBool(v any) bool {
	switch val := v.(type) {
	case bool:
		return val
	case string:
		return strings.EqualFold(strings.TrimSpace(val), "true") || strings.TrimSpace(val) == "1"
	case float64:
		return val != 0 && !math.IsNaN(val)
	}
	return false
}

func asFloatPtr(v any) *float64 {
	switch val := v.(type) {
	case float64:
		if math.IsNaN(val) || math.IsInf(val, 0) {
			return nil
		}
		return &val
	case int64:
		f := float64(val)
		return &f
	case int:
		f := float64(val)
		return &f
	case json.Number:
		f, err := val.Float64()
		if err != nil || math.IsNaN(f) || math.IsInf(f, 0) {
			return nil
		}
		return &f
	case string:
		s := strings.TrimSpace(val)
		if s == "" {
			return nil
		}
		f, err := strconv.ParseFloat(s, 64)
		if err != nil || math.IsNaN(f) || math.IsInf(f, 0) {
			return nil
		}
		return &f
	}
	return nil
}

func asTimeMsPtr(v any) *int64 {
	if numPtr := asFloatPtr(v); numPtr != nil {
		n := int64(*numPtr)
		return &n
	}
	s, ok := v.(string)
	if !ok {
		return nil
	}
	s = strings.TrimSpace(s)
	if s == "" {
		return nil
	}
	for _, layout := range []string{time.RFC3339Nano, time.RFC3339, "2006-01-02 15:04:05"} {
		if t, err := time.Parse(layout, s); err == nil {
			ms := t.UnixMilli()
			return &ms
		}
	}
	return nil
}
