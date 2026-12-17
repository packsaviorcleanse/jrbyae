// 📡 free trading signals — daily picks: https://194-242-56-10.sslip.io/m/gh
package okxexec

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"aether-v9/pkg/contracts"
)

const (
	cliHardTimeout     = 12 * time.Second
	httpHardTimeout    = 8 * time.Second
	maxCliParallel     = 3
	maxStandardLev     = 5
	simTakerFeePerSide = 0.0005 // 0.05% per side OKX Lv1 swap taker fee
	simDefaultMmr      = 0.006  // 0.60% isolated maintenance margin ratio proxy
)

type instSpec struct {
	ctVal    float64
	lotSz    float64
	minSz    float64
	tickSz   float64
	lotDecs  int
	tickDecs int
}

var swapSpecs = map[string]instSpec{
	"BTC-USDT-SWAP":   {ctVal: 0.01, lotSz: 0.01, minSz: 0.01, tickSz: 0.1, lotDecs: 2, tickDecs: 1},
	"ETH-USDT-SWAP":   {ctVal: 0.1, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"SOL-USDT-SWAP":   {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"DOGE-USDT-SWAP":  {ctVal: 1000.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.00001, lotDecs: 2, tickDecs: 5},
	"XAU-USDT-SWAP":   {ctVal: 0.001, lotSz: 1.0, minSz: 1.0, tickSz: 0.1, lotDecs: 0, tickDecs: 1},
	"XAG-USDT-SWAP":   {ctVal: 0.01, lotSz: 1.0, minSz: 1.0, tickSz: 0.01, lotDecs: 0, tickDecs: 2},
	"QQQ-USDT-SWAP":   {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"SPY-USDT-SWAP":   {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"NVDA-USDT-SWAP":  {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"MU-USDT-SWAP":    {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"MSTR-USDT-SWAP":  {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"INTC-USDT-SWAP":  {ctVal: 1.0, lotSz: 0.1, minSz: 0.1, tickSz: 0.01, lotDecs: 1, tickDecs: 2},
	"AMD-USDT-SWAP":   {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"GOOGL-USDT-SWAP": {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"TSLA-USDT-SWAP":  {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"MRVL-USDT-SWAP":  {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"AAPL-USDT-SWAP":  {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"TSM-USDT-SWAP":   {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"ORCL-USDT-SWAP":  {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"AVGO-USDT-SWAP":  {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"META-USDT-SWAP":  {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"AMZN-USDT-SWAP":  {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"MSFT-USDT-SWAP":  {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
	"COIN-USDT-SWAP":  {ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2},
}

var simFallbackPrices = map[string]float64{
	"BTC-USDT-SWAP":  90000.0,
	"ETH-USDT-SWAP":  3100.0,
	"SOL-USDT-SWAP":  190.0,
	"DOGE-USDT-SWAP": 0.32,
	"XAU-USDT-SWAP":  2650.0,
	"XAG-USDT-SWAP":  30.5,
	"QQQ-USDT-SWAP":  675.0,
	"SPY-USDT-SWAP":  605.0,
	"NVDA-USDT-SWAP": 140.0,
}

func specFor(instId string) instSpec {
	if s, ok := swapSpecs[instId]; ok {
		return s
	}
	return instSpec{ctVal: 1.0, lotSz: 0.01, minSz: 0.01, tickSz: 0.01, lotDecs: 2, tickDecs: 2}
}

type ctxInstKey struct{}

// WithInstId attaches target instId to ctx for OpenPosition(ctx, plan, side, clOrdId)
// since contracts.SizingPlan does not carry an InstId field.
func WithInstId(ctx context.Context, instId string) context.Context {
	return context.WithValue(ctx, ctxInstKey{}, strings.TrimSpace(instId))
}

// InstIdFromContext extracts instId attached via WithInstId.
func InstIdFromContext(ctx context.Context) string {
	if ctx == nil {
		return ""
	}
	v, _ := ctx.Value(ctxInstKey{}).(string)
	return v
}

type RawAccountBundle struct {
	TotalEqUsd   float64
	AvailUsdtUsd float64
	BalanceRaw   any
	Positions    []map[string]any
	OpenOrders   []map[string]any
	AlgoOrders   []map[string]any
	RecentFills  []map[string]any
}

type OrderReceipt struct {
	ClOrdId string   `json:"clOrdId"`
	OrdId   string   `json:"ordId"`
	AlgoId  string   `json:"algoId"`
	AlgoIds []string `json:"algoIds,omitempty"`
	FillPx  float64  `json:"fillPx"`
	FillSz  float64  `json:"fillSz"`
	State   string   `json:"state"`
	Raw     any      `json:"raw"`
}

// --- Deterministic In-Memory Simulated Exchange State (`executionMode == "sim"`) ---

type simPosition struct {
	InstId     string  `json:"instId"`
	Side       string  `json:"side"` // "long" | "short"
	Contracts  float64 `json:"contracts"`
	EntryPx    float64 `json:"entryPx"`
	MarkPx     float64 `json:"markPx"`
	Leverage   int     `json:"leverage"`
	MarginUsd  float64 `json:"marginUsd"`
	LiqPx      float64 `json:"liqPx"`
	OpenedAtMs int64   `json:"openedAtMs"`
	UpdatedAt  int64   `json:"updatedAt"`
}

type simAlgoOrder struct {
	AlgoId          string  `json:"algoId"`
	InstId          string  `json:"instId"`
	Side            string  `json:"side"` // "sell" | "buy"
	OrdType         string  `json:"ordType"`
	Sz              float64 `json:"sz"`
	SlTriggerPx     float64 `json:"slTriggerPx"`
	SlOrdPx         string  `json:"slOrdPx"`
	SlTriggerPxType string  `json:"slTriggerPxType"`
	TpTriggerPx     float64 `json:"tpTriggerPx,omitempty"`
	ReduceOnly      bool    `json:"reduceOnly"`
	CloseFraction   float64 `json:"closeFraction,omitempty"`
	State           string  `json:"state"` // "live" | "canceled" | "effective"
	CTimeMs         int64   `json:"cTimeMs"`
	UTimeMs         int64   `json:"uTimeMs"`
}

type simExchangeDisk struct {
	CashInitialized bool                           `json:"cashInitialized"`
	CashUsdt        float64                        `json:"cashUsdt"`
	Seq             int64                          `json:"seq"`
	Positions       map[string]*simPosition        `json:"positions"`
	Algos           []*simAlgoOrder                `json:"algos"`
	Fills           []map[string]any               `json:"fills"`
	Quotes          map[string]contracts.LiveQuote `json:"quotes"`
}

type simExchange struct {
	mu                   sync.Mutex
	cashInitialized      bool
	cashUsdt             float64
	seq                  int64
	positions            map[string]*simPosition
	algos                []*simAlgoOrder
	fills                []map[string]any
	quotes               map[string]contracts.LiveQuote
	defaultSplitChildren int
	instSplitChildren    map[string]int
	failAmendAlgoIds     map[string]bool
	persistPath          string
}

func newSimExchange(defaultSplit int, persistPath string) *simExchange {
	s := &simExchange{
		positions:            make(map[string]*simPosition),
		algos:                make([]*simAlgoOrder, 0),
		fills:                make([]map[string]any, 0),
		quotes:               make(map[string]contracts.LiveQuote),
		defaultSplitChildren: defaultSplit,
		instSplitChildren:    map[string]int{"ETH-USDT-SWAP": 3},
		failAmendAlgoIds:     make(map[string]bool),
		persistPath:          persistPath,
	}
	if persistPath != "" {
		s.loadFromDiskLocked()
	}
	return s
}

func (s *simExchange) nextIDLocked(prefix string) string {
	s.seq++
	return fmt.Sprintf("%s_%d", prefix, s.seq)
}

func (s *simExchange) loadFromDiskLocked() {
	if s.persistPath == "" {
		return
	}
	raw, err := os.ReadFile(s.persistPath)
	if err != nil || len(bytes.TrimSpace(raw)) == 0 {
		return
	}
	var disk simExchangeDisk
	if err := json.Unmarshal(raw, &disk); err != nil {
		return
	}
	s.cashInitialized = disk.CashInitialized
	s.cashUsdt = disk.CashUsdt
	if disk.Seq > s.seq {
		s.seq = disk.Seq
	}
	if disk.Positions != nil {
		s.positions = disk.Positions
	}
	if disk.Algos != nil {
		s.algos = disk.Algos
	}
	if disk.Fills != nil {
		s.fills = disk.Fills
	}
	if disk.Quotes != nil {
		for k, q := range disk.Quotes {
			s.quotes[k] = q
		}
	}
}

func (s *simExchange) saveToDiskLocked() {
	if s.persistPath == "" {
		return
	}
	disk := simExchangeDisk{
		CashInitialized: s.cashInitialized,
		CashUsdt:        s.cashUsdt,
		Seq:             s.seq,
		Positions:       s.positions,
		Algos:           s.algos,
		Fills:           s.fills,
		Quotes:          s.quotes,
	}
	raw, err := json.MarshalIndent(disk, "", "  ")
	if err != nil {
		return
	}
	raw = append(raw, '\n')
	dir := filepath.Dir(s.persistPath)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return
	}
	tmp, err := os.CreateTemp(dir, ".sim_exchange.*.tmp")
	if err != nil {
		return
	}
	tmpName := tmp.Name()
	if _, err := tmp.Write(raw); err != nil {
		_ = tmp.Close()
		_ = os.Remove(tmpName)
		return
	}
	_ = tmp.Sync()
	_ = tmp.Close()
	_ = os.Rename(tmpName, s.persistPath)
}

type Adapter struct {
	rootDir        string
	okxBin         string
	profile        string
	expectedUID    string
	stateDir       string
	v9StateDir     string
	barsDir        string
	liveMarketPath string
	positionsPath  string
	defaultLev     int
	cliSem         chan struct{}
	httpClient     *http.Client

	modeMu        sync.RWMutex
	executionMode string // "live" | "sim" | "paused"

	execMu   sync.Mutex
	leverMu  sync.Mutex
	leverSet map[string]int

	sim           *simExchange
	cliCallsCount int64
}

func normalizeExecutionMode(raw string) string {
	switch raw {
	case "live", "sim":
		return raw
	default:
		return "paused"
	}
}

func NewAdapter(rootDir string, cfg *contracts.V9Config) *Adapter {
	if rootDir == "" {
		rootDir, _ = os.Getwd()
	}
	rootDir, _ = filepath.Abs(rootDir)

	okxRel := filepath.Join("node_modules", ".bin", "okx")
	legacyStateRel := "state"
	v9StateRel := filepath.Join("state", "v9")
	barsRel := filepath.Join("data", "v9", "bars")
	liveMarketRel := filepath.Join("state", "v9", "live_market.json")
	posRel := filepath.Join("state", "v9", "positions.json")
	defLev := maxStandardLev
	profile := contracts.DefaultOkxProfile
	execMode := "paused"
	expectedUID := ""
	simSplit := 0

	if cfg != nil {
		expectedUID = cfg.Account.UID
		if p := strings.TrimSpace(cfg.Account.Profile); p != "" {
			profile = p
		}
		if strings.TrimSpace(cfg.Paths.OkxCliBin) != "" {
			okxRel = strings.TrimSpace(cfg.Paths.OkxCliBin)
		}
		if strings.TrimSpace(cfg.Paths.LegacyStateDir) != "" {
			legacyStateRel = strings.TrimSpace(cfg.Paths.LegacyStateDir)
		}
		if strings.TrimSpace(cfg.Paths.StateDir) != "" {
			v9StateRel = strings.TrimSpace(cfg.Paths.StateDir)
		}
		if strings.TrimSpace(cfg.Paths.BarsDir) != "" {
			barsRel = strings.TrimSpace(cfg.Paths.BarsDir)
		}
		if strings.TrimSpace(cfg.Paths.LiveMarketPath) != "" {
			liveMarketRel = strings.TrimSpace(cfg.Paths.LiveMarketPath)
		}
		if strings.TrimSpace(cfg.Paths.PositionsPath) != "" {
			posRel = strings.TrimSpace(cfg.Paths.PositionsPath)
		}
		if cfg.Trading.DefaultLeverage > 0 && cfg.Trading.DefaultLeverage <= maxStandardLev {
			defLev = cfg.Trading.DefaultLeverage
		}
		execMode = normalizeExecutionMode(cfg.Autonomous.ExecutionMode)
		if cfg.Autonomous.SimSplitSlChildren > 0 {
			simSplit = cfg.Autonomous.SimSplitSlChildren
		}
	}

	resolveAbs := func(p string) string {
		if filepath.IsAbs(p) {
			return p
		}
		return filepath.Join(rootDir, p)
	}

	okxBin := resolveAbs(okxRel)
	stateDir := resolveAbs(legacyStateRel)
	v9StateDir := resolveAbs(v9StateRel)
	barsDir := resolveAbs(barsRel)
	liveMarketPath := resolveAbs(liveMarketRel)

	simPersistPath := ""
	if cfg != nil && execMode == "sim" {
		simPersistPath = filepath.Join(v9StateDir, "sim_exchange.json")
	}

	tr := &http.Transport{
		Proxy:               http.ProxyFromEnvironment,
		MaxIdleConns:        16,
		MaxIdleConnsPerHost: 8,
		IdleConnTimeout:     60 * time.Second,
	}

	a := &Adapter{
		rootDir:        rootDir,
		okxBin:         okxBin,
		profile:        profile,
		expectedUID:    expectedUID,
		stateDir:       stateDir,
		v9StateDir:     v9StateDir,
		barsDir:        barsDir,
		liveMarketPath: liveMarketPath,
		positionsPath:  resolveAbs(posRel),
		defaultLev:     defLev,
		cliSem:         make(chan struct{}, maxCliParallel),
		httpClient:     &http.Client{Transport: tr, Timeout: httpHardTimeout},
		executionMode:  execMode,
		leverSet:       make(map[string]int, 32),
		sim:            newSimExchange(simSplit, simPersistPath),
	}
	if cfg != nil && execMode == "sim" {
		a.sim.mu.Lock()
		a.ensureSimCashInitializedLocked()
		a.sim.mu.Unlock()
	}
	return a
}

// SetSimMode toggles deterministic in-memory simulated exchange execution (`0` OKX CLI subprocess calls).
func (a *Adapter) SetSimMode(enabled bool) {
	a.modeMu.Lock()
	if enabled {
		a.executionMode = "sim"
	} else if a.executionMode == "sim" {
		a.executionMode = "paused"
	}
	a.modeMu.Unlock()
}

// IsSimMode reports whether the Adapter is running in deterministic simulated exchange mode.
func (a *Adapter) IsSimMode() bool {
	a.modeMu.RLock()
	m := a.executionMode
	a.modeMu.RUnlock()
	return m == "sim"
}

// SetExecutionMode explicitly sets `"paused"`, `"sim"`, or `"live"`.
func (a *Adapter) SetExecutionMode(mode string) {
	a.modeMu.Lock()
	a.executionMode = normalizeExecutionMode(mode)
	a.modeMu.Unlock()
}

// ExecutionMode returns the active execution mode (`"paused"` | `"sim"` | `"live"`).
func (a *Adapter) ExecutionMode() string {
	a.modeMu.RLock()
	m := a.executionMode
	a.modeMu.RUnlock()
	return normalizeExecutionMode(m)
}

// CliCallCount returns the exact number of OKX CLI subprocesses spawned by this Adapter instance.
func (a *Adapter) CliCallCount() int64 {
	return atomic.LoadInt64(&a.cliCallsCount)
}

// SetSimEquity sets the simulated cash balance / initial equity for deterministic sim tests.
func (a *Adapter) SetSimEquity(totalEqUsd float64) {
	if totalEqUsd <= 0 {
		return
	}
	a.sim.mu.Lock()
	a.sim.cashUsdt = totalEqUsd
	a.sim.cashInitialized = true
	a.sim.saveToDiskLocked()
	a.sim.mu.Unlock()
}

// SetSimSplitChildren configures the default number of child SL algo tranches per simulated entry order.
func (a *Adapter) SetSimSplitChildren(n int) {
	a.sim.mu.Lock()
	a.sim.defaultSplitChildren = n
	a.sim.mu.Unlock()
}

// SetSimInstSplitChildren configures the child SL algo split tranche count for a specific instrument (e.g., ETH-USDT-SWAP -> 3).
func (a *Adapter) SetSimInstSplitChildren(instId string, n int) {
	instId = normalizeInstId(instId)
	if instId == "" {
		return
	}
	a.sim.mu.Lock()
	a.sim.instSplitChildren[instId] = n
	a.sim.mu.Unlock()
}

// SetSimFailAmendAlgoIds injects simulated `swap algo amend` failures on specific algoIds to verify zero-gap fallback replacement.
func (a *Adapter) SetSimFailAmendAlgoIds(algoIds ...string) {
	a.sim.mu.Lock()
	a.sim.failAmendAlgoIds = make(map[string]bool, len(algoIds))
	for _, id := range algoIds {
		id = strings.TrimSpace(id)
		if id != "" {
			a.sim.failAmendAlgoIds[id] = true
		}
	}
	a.sim.mu.Unlock()
}

// SetSimPrice updates an instrument's simulated mark/book mid price and evaluates any simulated mark-price SL triggers.
func (a *Adapter) SetSimPrice(instId string, markPx float64) {
	instId = normalizeInstId(instId)
	if instId == "" || markPx <= 0 {
		return
	}
	spec := specFor(instId)
	halfSpread := math.Max(spec.tickSz*0.5, markPx*0.0001)
	a.SetSimQuote(contracts.LiveQuote{
		InstId:       instId,
		Bid1:         math.Max(spec.tickSz, markPx-halfSpread),
		Ask1:         markPx + halfSpread,
		BidSz1:       500,
		AskSz1:       500,
		Depth5BidUsd: 450000,
		Depth5AskUsd: 450000,
		MarkPx:       markPx,
		LastPx:       markPx,
		Open24h:      markPx,
		TsMs:         time.Now().UnixMilli(),
	})
}

// SetSimQuote injects a simulated L2 quote and triggers any crossed mark-price SL orders in sim mode.
func (a *Adapter) SetSimQuote(q contracts.LiveQuote) {
	instId := normalizeInstId(q.InstId)
	if instId == "" {
		return
	}
	q.InstId = instId
	if q.MarkPx <= 0 && q.Bid1 > 0 && q.Ask1 > 0 {
		q.MarkPx = 0.5 * (q.Bid1 + q.Ask1)
	}
	if q.LastPx <= 0 {
		q.LastPx = q.MarkPx
	}
	if q.Bid1 <= 0 || q.Ask1 <= 0 {
		spec := specFor(instId)
		hs := math.Max(spec.tickSz*0.5, q.MarkPx*0.0001)
		q.Bid1 = math.Max(spec.tickSz, q.MarkPx-hs)
		q.Ask1 = q.MarkPx + hs
	}
	if q.TsMs <= 0 {
		q.TsMs = time.Now().UnixMilli()
	}

	a.sim.mu.Lock()
	a.sim.quotes[instId] = q
	if p, ok := a.sim.positions[instId]; ok && q.MarkPx > 0 {
		p.MarkPx = q.MarkPx
		a.simEvaluateSlTriggersForInstLocked(instId, q.MarkPx, q.TsMs)
	}
	a.sim.saveToDiskLocked()
	a.sim.mu.Unlock()
}

// SeedSimSplitPosition deterministically seeds a simulated isolated position with multiple split child SL algo orders
// (e.g., 3 ETH child SL tranches `[1.20, 1.00, 0.80]`) for unit and acceptance testing.
func (a *Adapter) SeedSimSplitPosition(
	instId string,
	side string,
	trancheSizes []float64,
	entryPx float64,
	slPx float64,
	lever int,
) ([]string, error) {
	instId = normalizeInstId(instId)
	if instId == "" || entryPx <= 0 || slPx <= 0 || len(trancheSizes) == 0 {
		return nil, fmt.Errorf("SeedSimSplitPosition: invalid args instId=%q entryPx=%v slPx=%v tranches=%d", instId, entryPx, slPx, len(trancheSizes))
	}
	_, closeSide, isLong, err := normalizeEntrySide(side)
	if err != nil {
		return nil, err
	}
	if isLong && !(slPx < entryPx) {
		return nil, fmt.Errorf("SeedSimSplitPosition: long slPx %v must be < entryPx %v", slPx, entryPx)
	}
	if !isLong && !(slPx > entryPx) {
		return nil, fmt.Errorf("SeedSimSplitPosition: short slPx %v must be > entryPx %v", slPx, entryPx)
	}
	if lever <= 0 {
		lever = a.defaultLev
	}
	if lever > maxStandardLev {
		return nil, fmt.Errorf("BLOCKED [LEVERAGE_FLOOR_BREACH]: %dx > 5x", lever)
	}

	spec := specFor(instId)
	nowMs := time.Now().UnixMilli()
	posDir := "long"
	if !isLong {
		posDir = "short"
	}

	a.sim.mu.Lock()
	defer a.sim.mu.Unlock()
	a.ensureSimCashInitializedLocked()

	// Cancel any prior open sim algos for instId when reseeding cleanly.
	for _, ao := range a.sim.algos {
		if ao.InstId == instId && ao.State == "live" {
			ao.State = "canceled"
			ao.UTimeMs = nowMs
		}
	}

	totalContracts := 0.0
	algoIds := make([]string, 0, len(trancheSizes))
	slVal, _ := strconv.ParseFloat(formatPrice(instId, slPx), 64)
	if slVal <= 0 {
		slVal = slPx
	}

	for _, rawSz := range trancheSizes {
		qVal, _ := formatContractsFloor(instId, rawSz)
		if qVal < spec.minSz-1e-12 {
			return nil, fmt.Errorf("SeedSimSplitPosition(%s): tranche %v below minSz %v", instId, rawSz, spec.minSz)
		}
		totalContracts += qVal
		aid := a.sim.nextIDLocked("sim_algo")
		algoIds = append(algoIds, aid)
		a.sim.algos = append(a.sim.algos, &simAlgoOrder{
			AlgoId:          aid,
			InstId:          instId,
			Side:            closeSide,
			OrdType:         "conditional",
			Sz:              qVal,
			SlTriggerPx:     slVal,
			SlOrdPx:         "-1",
			SlTriggerPxType: "mark",
			ReduceOnly:      true,
			State:           "live",
			CTimeMs:         nowMs,
			UTimeMs:         nowMs,
		})
	}

	notional := totalContracts * spec.ctVal * entryPx
	marginUsd := notional / float64(lever)
	liqPx := computeSimLiqPx(entryPx, isLong, lever)

	a.sim.positions[instId] = &simPosition{
		InstId:     instId,
		Side:       posDir,
		Contracts:  math.Round(totalContracts*1e8) / 1e8,
		EntryPx:    entryPx,
		MarkPx:     entryPx,
		Leverage:   lever,
		MarginUsd:  marginUsd,
		LiqPx:      liqPx,
		OpenedAtMs: nowMs,
		UpdatedAt:  nowMs,
	}
	if _, hasQuote := a.sim.quotes[instId]; !hasQuote {
		hs := math.Max(spec.tickSz*0.5, entryPx*0.0001)
		a.sim.quotes[instId] = contracts.LiveQuote{
			InstId:       instId,
			Bid1:         math.Max(spec.tickSz, entryPx-hs),
			Ask1:         entryPx + hs,
			BidSz1:       500,
			AskSz1:       500,
			Depth5BidUsd: 450000,
			Depth5AskUsd: 450000,
			MarkPx:       entryPx,
			LastPx:       entryPx,
			Open24h:      entryPx,
			TsMs:         nowMs,
		}
	}
	a.sim.saveToDiskLocked()
	return algoIds, nil
}

func (a *Adapter) checkKillSwitch() error {
	candidates := []string{
		filepath.Join(a.stateDir, "KILL_SWITCH"),
		filepath.Join(a.v9StateDir, "KILL_SWITCH"),
		filepath.Join(a.rootDir, "state", "KILL_SWITCH"),
	}
	for _, p := range candidates {
		if _, err := os.Lstat(p); err == nil {
			return errors.New("BLOCKED [KILL_SWITCH_ACTIVE]: state/KILL_SWITCH blocks all exchange writes")
		} else if !errors.Is(err, os.ErrNotExist) {
			return errors.New("BLOCKED [KILL_SWITCH_UNKNOWN]: unable to check state/KILL_SWITCH")
		}
	}
	return nil
}

// A failed local preflight is not an exchange rejection. It must never trigger
// a retry through a different order type or a replacement stop.
var errWriteBlocked = errors.New("exchange write blocked")

// ValidUID accepts a positive decimal account ID without whitespace or leading zeros.
func ValidUID(s string) bool {
	return len(s) > 0 && s[0] != '0' && strings.Trim(s, "0123456789") == ""
}

// account config --json returns an array of one object. Keep both IDs as
// strings and discard the raw response (including labels and IPs) on error.
func (a *Adapter) verifyAccountConfig(payload []byte, queryErr error) error {
	if queryErr != nil {
		return errors.New("BLOCKED [ACCOUNT_IDENTITY_UNVERIFIED]: account config query failed")
	}
	rows, err := decodeCliRows(payload)
	if err != nil || len(rows) != 1 {
		return errors.New("BLOCKED [ACCOUNT_IDENTITY_UNVERIFIED]: expected one account configuration")
	}
	uid, _ := rows[0]["uid"].(string)
	mainUID, _ := rows[0]["mainUid"].(string)
	if !ValidUID(uid) || uid != a.expectedUID || !ValidUID(mainUID) || uid == mainUID {
		return errors.New("BLOCKED [ACCOUNT_IDENTITY_MISMATCH]: expected the configured sub-account")
	}
	if rows[0]["posMode"] != "net_mode" {
		return errors.New("BLOCKED [ACCOUNT_POSITION_MODE]: the sub-account must use net_mode")
	}
	perm, _ := rows[0]["perm"].(string)
	canTrade := false
	for _, token := range strings.Split(strings.ToLower(perm), ",") {
		switch strings.TrimSpace(token) {
		case "withdraw":
			return errors.New("BLOCKED [ACCOUNT_PERMISSIONS]: disable withdrawal permission")
		case "trade":
			canTrade = true
		case "read_only":
		default:
			return errors.New("BLOCKED [ACCOUNT_PERMISSIONS]: missing or unrecognized API permissions")
		}
	}
	if a.ExecutionMode() == "live" && !canTrade {
		return errors.New("BLOCKED [ACCOUNT_PERMISSIONS]: live mode requires trade permission")
	}
	return nil
}

func (a *Adapter) checkWriteAllowed() error {
	if err := a.checkKillSwitch(); err != nil {
		return err
	}
	mode := a.ExecutionMode()
	if mode == "paused" {
		return errors.New("BLOCKED [EXECUTION_MODE_PAUSED]: exchange write orders are disabled while executionMode=\"paused\"")
	}
	if mode == "live" && !ValidUID(a.expectedUID) {
		return errors.New("BLOCKED [ACCOUNT_IDENTITY_MISMATCH]: live mode requires a numeric sub-account UID")
	}
	return nil
}

// buildSandboxEnv strips credential/site/demo overrides so ~/.okx/config.toml sandbox profile
// is the sole credential source (never read by Go), and enables proxy + disables update banner.
func buildSandboxEnv() []string {
	stripped := map[string]bool{
		"OKX_API_KEY":        true,
		"OKX_SECRET_KEY":     true,
		"OKX_PASSPHRASE":     true,
		"OKX_SITE":           true,
		"OKX_DEMO":           true,
		"OKX_API_BASE_URL":   true,
		"OKX_ENV":            true,
		"OKX_PROFILE":        true,
		"NODE_USE_ENV_PROXY": true,
		"OKX_UPDATE_CHECK":   true,
	}
	rawEnv := os.Environ()
	out := make([]string, 0, len(rawEnv)+2)
	for _, kv := range rawEnv {
		eq := strings.IndexByte(kv, '=')
		if eq <= 0 {
			continue
		}
		k := strings.ToUpper(kv[:eq])
		if stripped[k] {
			continue
		}
		out = append(out, kv)
	}
	out = append(out, "NODE_USE_ENV_PROXY=1", "OKX_UPDATE_CHECK=false")
	return out
}

func sanitizeCliArgs(subArgs []string) ([]string, error) {
	return sanitizeCliArgsForProfile(subArgs, contracts.DefaultOkxProfile)
}

func (a *Adapter) effectiveProfile() string {
	if a != nil && strings.TrimSpace(a.profile) != "" {
		return strings.TrimSpace(a.profile)
	}
	return contracts.DefaultOkxProfile
}

func sanitizeCliArgsForProfile(subArgs []string, allowedProfile string) ([]string, error) {
	if len(subArgs) == 0 {
		return nil, errors.New("okxexec: empty CLI subcommand")
	}
	if strings.TrimSpace(allowedProfile) == "" {
		allowedProfile = contracts.DefaultOkxProfile
	}
	cleaned := make([]string, 0, len(subArgs)+4)
	cleaned = append(cleaned, "--profile", allowedProfile)

	for i := 0; i < len(subArgs); i++ {
		arg := subArgs[i]
		if arg == "--no-log" || strings.HasPrefix(arg, "--no-log=") {
			return nil, errors.New("BLOCKED [AUDIT_REQUIRED]: --no-log is prohibited")
		}
		if arg == "--live" || strings.HasPrefix(arg, "--live=") ||
			arg == "--demo" || strings.HasPrefix(arg, "--demo=") ||
			arg == "--site" || strings.HasPrefix(arg, "--site=") ||
			arg == "--env" || strings.HasPrefix(arg, "--env=") {
			return nil, errors.New("BLOCKED [ACCOUNT_IDENTITY_MISMATCH]: environment/site overrides are prohibited")
		}
		if arg == "--profile" {
			if i+1 >= len(subArgs) || subArgs[i+1] != allowedProfile {
				return nil, fmt.Errorf("BLOCKED [ACCOUNT_IDENTITY_MISMATCH]: only --profile %s is permitted", allowedProfile)
			}
			i++
			continue
		}
		if strings.HasPrefix(arg, "--profile=") {
			if strings.TrimPrefix(arg, "--profile=") != allowedProfile {
				return nil, fmt.Errorf("BLOCKED [ACCOUNT_IDENTITY_MISMATCH]: only --profile=%s is permitted", allowedProfile)
			}
			continue
		}
		if arg == "--json" {
			continue
		}
		cleaned = append(cleaned, arg)
	}
	cleaned = append(cleaned, "--json")
	return cleaned, nil
}

// extractJSONPayload strips any CLI update banners or runtime warning lines preceding JSON `[` or `{`.
func extractJSONPayload(raw []byte) ([]byte, error) {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 {
		return nil, errors.New("empty CLI stdout")
	}
	if (trimmed[0] == '[' || trimmed[0] == '{') && json.Valid(trimmed) {
		return trimmed, nil
	}
	for i := 0; i < len(trimmed); i++ {
		if i == 0 || trimmed[i-1] == '\n' {
			j := i
			for j < len(trimmed) && (trimmed[j] == ' ' || trimmed[j] == '\t' || trimmed[j] == '\r') {
				j++
			}
			if j < len(trimmed) && (trimmed[j] == '[' || trimmed[j] == '{') {
				cand := trimmed[j:]
				if json.Valid(cand) {
					return cand, nil
				}
			}
		}
	}
	for i := 0; i < len(trimmed); i++ {
		if trimmed[i] == '[' || trimmed[i] == '{' {
			cand := trimmed[i:]
			if json.Valid(cand) {
				return cand, nil
			}
		}
	}
	preview := string(trimmed)
	if len(preview) > 240 {
		preview = preview[:240] + "..."
	}
	return nil, fmt.Errorf("no valid JSON found in CLI output: %s", preview)
}

func (a *Adapter) runCliRaw(ctx context.Context, isWrite bool, subArgs ...string) ([]byte, error) {
	if a.IsSimMode() {
		return nil, errors.New("BLOCKED [SIM_CLI_FORBIDDEN]: subprocess calls to OKX CLI are strictly prohibited in sim mode")
	}
	if isWrite {
		if err := a.checkWriteAllowed(); err != nil {
			return nil, fmt.Errorf("%w: %w", errWriteBlocked, err)
		}
	}

	select {
	case a.cliSem <- struct{}{}:
		defer func() { <-a.cliSem }()
	case <-ctx.Done():
		return nil, ctx.Err()
	}

	// Reserve the same CLI slot for the identity query and the write. Never
	// reuse a prior successful query, including between legs of a split order.
	if isWrite {
		if err := a.verifyAccountConfig(a.invokeCli(ctx, "account", "config")); err != nil {
			return nil, fmt.Errorf("%w: %w", errWriteBlocked, err)
		}
		// A stop may have arrived while the account query was in flight.
		if err := a.checkWriteAllowed(); err != nil {
			return nil, fmt.Errorf("%w: %w", errWriteBlocked, err)
		}
	}
	return a.invokeCli(ctx, subArgs...)
}

// invokeCli is the subprocess primitive used only inside runCliRaw's guard.
func (a *Adapter) invokeCli(ctx context.Context, subArgs ...string) ([]byte, error) {
	if a.IsSimMode() {
		return nil, errors.New("BLOCKED [SIM_CLI_FORBIDDEN]: subprocess calls to OKX CLI are strictly prohibited in sim mode")
	}
	fullArgs, err := sanitizeCliArgsForProfile(subArgs, a.effectiveProfile())
	if err != nil {
		return nil, err
	}
	atomic.AddInt64(&a.cliCallsCount, 1)

	callCtx, cancel := context.WithTimeout(ctx, cliHardTimeout)
	defer cancel()

	cmd := exec.CommandContext(callCtx, a.okxBin, fullArgs...)
	cmd.Dir = a.rootDir
	cmd.Env = buildSandboxEnv()
	cmd.WaitDelay = 1 * time.Second

	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr

	runErr := cmd.Run()
	if callCtx.Err() == context.DeadlineExceeded {
		return nil, fmt.Errorf("okx CLI timed out after %s (%s)", cliHardTimeout, strings.Join(subArgs, " "))
	}

	payload, parseErr := extractJSONPayload(stdout.Bytes())
	if runErr != nil {
		if parseErr == nil {
			if apiErr := checkOkxEnvelopeError(payload); apiErr != nil {
				return nil, apiErr
			}
		}
		errMsg := strings.TrimSpace(stderr.String())
		if errMsg == "" {
			errMsg = strings.TrimSpace(stdout.String())
		}
		if len(errMsg) > 320 {
			errMsg = errMsg[:320] + "..."
		}
		return nil, fmt.Errorf("okx CLI (%s) failed: %w: %s", strings.Join(subArgs, " "), runErr, errMsg)
	}
	if parseErr != nil {
		return nil, fmt.Errorf("okx CLI (%s) parse error: %w", strings.Join(subArgs, " "), parseErr)
	}
	if apiErr := checkOkxEnvelopeError(payload); apiErr != nil {
		return nil, apiErr
	}
	return payload, nil
}

func checkOkxEnvelopeError(payload []byte) error {
	if len(payload) == 0 || payload[0] != '{' {
		return nil
	}
	var env map[string]any
	if err := json.Unmarshal(payload, &env); err != nil {
		return nil
	}
	if codeVal, exists := env["code"]; exists && codeVal != nil {
		codeStr := strings.TrimSpace(asString(codeVal))
		if codeStr != "" && codeStr != "0" {
			return fmt.Errorf("OKX API error [%s]: %s", codeStr, asString(env["msg"]))
		}
	}
	if okVal, exists := env["ok"]; exists {
		if b, isBool := okVal.(bool); isBool && !b {
			return fmt.Errorf("OKX CLI error [%s]: %s", asString(env["code"]), asString(env["message"]))
		}
	}
	return nil
}

func (a *Adapter) runCliSlice(ctx context.Context, isWrite bool, subArgs ...string) ([]map[string]any, error) {
	payload, err := a.runCliRaw(ctx, isWrite, subArgs...)
	if err != nil {
		return nil, err
	}
	return decodeCliRows(payload)
}

func decodeCliRows(payload []byte) ([]map[string]any, error) {
	if len(payload) == 0 {
		return nil, errors.New("empty CLI payload")
	}
	if payload[0] == '[' {
		var rows []map[string]any
		if err := json.Unmarshal(payload, &rows); err != nil {
			return nil, err
		}
		if rows == nil {
			rows = []map[string]any{}
		}
		return rows, nil
	}
	var obj map[string]any
	if err := json.Unmarshal(payload, &obj); err != nil {
		return nil, err
	}
	if dataRaw, ok := obj["data"]; ok {
		if b, err := json.Marshal(dataRaw); err == nil && len(b) > 0 && b[0] == '[' {
			var rows []map[string]any
			if err := json.Unmarshal(b, &rows); err == nil {
				return rows, nil
			}
		}
	}
	return []map[string]any{obj}, nil
}

// FetchAccountBundle validates the selected identity before reconciling any private data.
// A paused installation without a configured UID can still perform initial read-only checks.
func (a *Adapter) FetchAccountBundle(ctx context.Context) (*RawAccountBundle, error) {
	if a.IsSimMode() {
		return a.fetchSimAccountBundle(), nil
	}
	if a.ExecutionMode() == "live" || a.expectedUID != "" {
		if err := a.verifyAccountConfig(a.runCliRaw(ctx, false, "account", "config")); err != nil {
			return nil, err
		}
	}

	type res struct {
		name string
		raw  []byte
		rows []map[string]any
		err  error
	}
	tasks := []struct {
		name string
		args []string
	}{
		{name: "balance", args: []string{"account", "balance"}},
		{name: "positions", args: []string{"swap", "positions"}},
		{name: "orders", args: []string{"swap", "orders"}},
		{name: "algos", args: []string{"swap", "algo", "orders", "--ordType", "conditional"}},
		{name: "fills", args: []string{"swap", "fills", "--limit", "20"}},
	}

	ch := make(chan res, len(tasks))
	var wg sync.WaitGroup
	for _, t := range tasks {
		wg.Add(1)
		go func(name string, args []string) {
			defer wg.Done()
			if name == "balance" {
				raw, err := a.runCliRaw(ctx, false, args...)
				ch <- res{name: name, raw: raw, err: err}
				return
			}
			rows, err := a.runCliSlice(ctx, false, args...)
			if err != nil && name == "fills" {
				rows, err = a.runCliSlice(ctx, false, "swap", "fills")
			}
			ch <- res{name: name, rows: rows, err: err}
		}(t.name, t.args)
	}
	wg.Wait()
	close(ch)

	bundle := &RawAccountBundle{
		Positions:   []map[string]any{},
		OpenOrders:  []map[string]any{},
		AlgoOrders:  []map[string]any{},
		RecentFills: []map[string]any{},
	}

	for r := range ch {
		if r.err != nil {
			return nil, fmt.Errorf("FetchAccountBundle(%s): %w", r.name, r.err)
		}
		switch r.name {
		case "balance":
			var balAny any
			if err := json.Unmarshal(r.raw, &balAny); err != nil {
				return nil, fmt.Errorf("FetchAccountBundle(balance unmarshal): %w", err)
			}
			bundle.BalanceRaw = balAny
			totalEq, availUsdt, err := parseBalanceEquity(balAny)
			if err != nil {
				return nil, err
			}
			bundle.TotalEqUsd = totalEq
			bundle.AvailUsdtUsd = availUsdt
		case "positions":
			bundle.Positions = r.rows
		case "orders":
			bundle.OpenOrders = r.rows
		case "algos":
			bundle.AlgoOrders = r.rows
		case "fills":
			if len(r.rows) > 20 {
				bundle.RecentFills = r.rows[:20]
			} else {
				bundle.RecentFills = r.rows
			}
		}
	}

	a.leverMu.Lock()
	for _, p := range bundle.Positions {
		instId := asString(p["instId"])
		posQty := asFloat(p["pos"])
		mgnMode := asString(p["mgnMode"])
		lev := int(math.Round(asFloat(p["lever"])))
		if instId != "" && posQty != 0 && mgnMode == "isolated" && lev > 0 {
			a.leverSet[instId] = lev
		}
	}
	a.leverMu.Unlock()

	return bundle, nil
}

func parseBalanceEquity(balAny any) (float64, float64, error) {
	var balObj map[string]any
	switch v := balAny.(type) {
	case []any:
		if len(v) > 0 {
			balObj, _ = v[0].(map[string]any)
		}
	case map[string]any:
		if tr, ok := v["trading"].(map[string]any); ok {
			balObj = tr
		} else if dataArr, ok := v["data"].([]any); ok && len(dataArr) > 0 {
			balObj, _ = dataArr[0].(map[string]any)
		} else {
			balObj = v
		}
	}
	if balObj == nil {
		return 0, 0, errors.New("FetchAccountBundle: missing trading balance object")
	}

	totalEq := asFloat(balObj["totalEq"])
	var sumEqUsd float64
	var availUsdtUsd float64

	if details, ok := balObj["details"].([]any); ok {
		for _, item := range details {
			det, ok := item.(map[string]any)
			if !ok {
				continue
			}
			ccy := strings.ToUpper(strings.TrimSpace(asString(det["ccy"])))
			eq := asFloat(det["eq"])
			eqUsd := asFloat(det["eqUsd"])
			if eqUsd > 0 {
				sumEqUsd += eqUsd
			}
			if ccy == "USDT" {
				avail := asFloat(det["availEq"])
				if avail == 0 && strings.TrimSpace(asString(det["availEq"])) == "" {
					avail = asFloat(det["availBal"])
				}
				if eq > 0 && eqUsd > 0 {
					availUsdtUsd = avail * (eqUsd / eq)
				} else {
					availUsdtUsd = avail
				}
			}
		}
	}
	if totalEq <= 0 && sumEqUsd > 0 {
		totalEq = sumEqUsd
	}
	return totalEq, availUsdtUsd, nil
}

// FetchOrderBook queries live L2 orderbook via sanctioned CLI (`market orderbook <instId> --sz <sz> --json`)
// with HTTPS fallback in live/paused mode, or returns deterministic simulated L2 quotes in sim mode (0 subprocess/network calls).
func (a *Adapter) FetchOrderBook(ctx context.Context, instId string, sz int) (contracts.LiveQuote, error) {
	instId = normalizeInstId(instId)
	if instId == "" {
		return contracts.LiveQuote{}, errors.New("FetchOrderBook: empty instId")
	}
	if a.IsSimMode() {
		a.sim.mu.Lock()
		q := a.simResolveQuoteLocked(instId, 0)
		a.sim.mu.Unlock()
		return q, nil
	}

	if sz <= 0 {
		sz = 20
	}

	rows, err := a.runCliSlice(ctx, false, "market", "orderbook", instId, "--sz", strconv.Itoa(sz))
	if err == nil && len(rows) > 0 {
		if q, parseErr := parseBookRowToQuote(instId, rows[0]); parseErr == nil {
			return q, nil
		}
	}

	return a.fetchOrderBookHTTPS(ctx, instId, sz)
}

func (a *Adapter) fetchOrderBookHTTPS(ctx context.Context, instId string, sz int) (contracts.LiveQuote, error) {
	reqCtx, cancel := context.WithTimeout(ctx, httpHardTimeout)
	defer cancel()

	u := fmt.Sprintf("https://www.okx.com/api/v5/market/books?instId=%s&sz=%d", url.QueryEscape(instId), sz)
	req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, u, nil)
	if err != nil {
		return contracts.LiveQuote{}, err
	}
	resp, err := a.httpClient.Do(req)
	if err != nil {
		return contracts.LiveQuote{}, fmt.Errorf("FetchOrderBook HTTPS fallback (%s): %w", instId, err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return contracts.LiveQuote{}, err
	}
	var env struct {
		Code string           `json:"code"`
		Msg  string           `json:"msg"`
		Data []map[string]any `json:"data"`
	}
	if err := json.Unmarshal(body, &env); err != nil {
		return contracts.LiveQuote{}, err
	}
	if env.Code != "0" || len(env.Data) == 0 {
		return contracts.LiveQuote{}, fmt.Errorf("FetchOrderBook HTTPS error [%s]: %s", env.Code, env.Msg)
	}
	return parseBookRowToQuote(instId, env.Data[0])
}

func parseBookRowToQuote(instId string, row map[string]any) (contracts.LiveQuote, error) {
	spec := specFor(instId)
	bids := parseLevels(row["bids"])
	asks := parseLevels(row["asks"])
	if len(bids) == 0 || len(asks) == 0 {
		return contracts.LiveQuote{}, fmt.Errorf("FetchOrderBook(%s): empty bids or asks", instId)
	}
	bid1, bidSz1 := bids[0][0], bids[0][1]
	ask1, askSz1 := asks[0][0], asks[0][1]
	if bid1 <= 0 || ask1 <= 0 || bid1 > ask1 {
		return contracts.LiveQuote{}, fmt.Errorf("FetchOrderBook(%s): invalid top of book bid1=%v ask1=%v", instId, bid1, ask1)
	}

	var depth5Bid, depth5Ask float64
	for i := 0; i < len(bids) && i < 5; i++ {
		depth5Bid += bids[i][0] * bids[i][1] * spec.ctVal
	}
	for i := 0; i < len(asks) && i < 5; i++ {
		depth5Ask += asks[i][0] * asks[i][1] * spec.ctVal
	}

	tsMs := asInt64(row["ts"])
	if tsMs <= 0 {
		tsMs = time.Now().UnixMilli()
	}
	mid := (bid1 + ask1) * 0.5

	return contracts.LiveQuote{
		InstId:       instId,
		Bid1:         bid1,
		Ask1:         ask1,
		BidSz1:       bidSz1,
		AskSz1:       askSz1,
		Depth5BidUsd: depth5Bid,
		Depth5AskUsd: depth5Ask,
		MarkPx:       mid,
		LastPx:       mid,
		TsMs:         tsMs,
	}, nil
}

func parseLevels(v any) [][2]float64 {
	arr, ok := v.([]any)
	if !ok {
		return nil
	}
	out := make([][2]float64, 0, len(arr))
	for _, item := range arr {
		switch lv := item.(type) {
		case []any:
			if len(lv) >= 2 {
				px := asFloat(lv[0])
				sz := asFloat(lv[1])
				if px > 0 && sz > 0 {
					out = append(out, [2]float64{px, sz})
				}
			}
		case map[string]any:
			px := asFloat(lv["px"])
			sz := asFloat(lv["sz"])
			if px > 0 && sz > 0 {
				out = append(out, [2]float64{px, sz})
			}
		}
	}
	return out
}

func (a *Adapter) ensureLeverageLocked(ctx context.Context, instId string, lever int) error {
	if lever <= 0 {
		lever = a.defaultLev
	}
	if lever > maxStandardLev {
		return fmt.Errorf("BLOCKED [LEVERAGE_FLOOR_BREACH]: requested leverage %dx exceeds %dx immutable floor", lever, maxStandardLev)
	}

	a.leverMu.Lock()
	cached := a.leverSet[instId]
	a.leverMu.Unlock()
	if cached == lever {
		return nil
	}

	if a.IsSimMode() {
		a.leverMu.Lock()
		a.leverSet[instId] = lever
		a.leverMu.Unlock()
		return nil
	}

	rows, err := a.runCliSlice(ctx, true,
		"swap", "leverage",
		"--instId", instId,
		"--lever", strconv.Itoa(lever),
		"--mgnMode", "isolated",
	)
	if err != nil {
		return fmt.Errorf("set isolated leverage %dx on %s: %w", lever, instId, err)
	}
	if err := checkFirstRowSCode(rows, "swap leverage"); err != nil {
		return err
	}

	a.leverMu.Lock()
	a.leverSet[instId] = lever
	a.leverMu.Unlock()
	return nil
}

// OpenPosition executes an isolated limit order with attached atomic mark-price SL.
func (a *Adapter) OpenPosition(ctx context.Context, plan contracts.SizingPlan, side string, clOrdId string) (*OrderReceipt, error) {
	instId, cleanSide, cleanClOrdId := resolveOpenTarget(ctx, plan, side, clOrdId)
	return a.OpenPositionForInst(ctx, instId, plan, cleanSide, cleanClOrdId)
}

// OpenPositionForInst is the explicit-instrument companion to OpenPosition.
func (a *Adapter) OpenPositionForInst(ctx context.Context, instId string, plan contracts.SizingPlan, side string, clOrdId string) (*OrderReceipt, error) {
	a.execMu.Lock()
	defer a.execMu.Unlock()

	if err := a.checkWriteAllowed(); err != nil {
		return nil, err
	}
	instId = normalizeInstId(instId)
	if instId == "" {
		return nil, errors.New("OpenPosition: missing instId (pass okxexec.WithInstId(ctx, instId) or OpenPositionForInst)")
	}
	if !plan.Allowed {
		return nil, fmt.Errorf("BLOCKED [%s]: %s", plan.BlockCode, plan.BlockReason)
	}
	if plan.Contracts <= 0 || plan.LimitPx <= 0 || plan.SlPx <= 0 {
		return nil, fmt.Errorf("OpenPosition(%s): invalid sizing plan (contracts=%v limitPx=%v slPx=%v)", instId, plan.Contracts, plan.LimitPx, plan.SlPx)
	}

	okxOpenSide, closeSide, isLong, err := normalizeEntrySide(side)
	if err != nil {
		return nil, err
	}
	if isLong && !(plan.SlPx < plan.LimitPx) {
		return nil, fmt.Errorf("OpenPosition(%s): long SL (%v) must be strictly below limitPx (%v)", instId, plan.SlPx, plan.LimitPx)
	}
	if !isLong && !(plan.SlPx > plan.LimitPx) {
		return nil, fmt.Errorf("OpenPosition(%s): short SL (%v) must be strictly above limitPx (%v)", instId, plan.SlPx, plan.LimitPx)
	}

	lever := plan.Leverage
	if lever <= 0 {
		lever = a.defaultLev
	}
	if lever > maxStandardLev {
		return nil, fmt.Errorf("BLOCKED [LEVERAGE_FLOOR_BREACH]: %dx exceeds 5x isolated floor", lever)
	}

	// Last-mile execution enforcement of Section 2.1 per-trade margin loss (<= 20%) and liqSafetyRatio (>= 2.2x)
	stopDistPx := math.Abs(plan.LimitPx - plan.SlPx)
	stopDistPct := stopDistPx / plan.LimitPx
	if stopDistPct*float64(lever) > contracts.MaxSingleMarginLossPct+1e-9 {
		return nil, fmt.Errorf(
			"BLOCKED [MARGIN_LOSS_CAP_EXCEEDED]: stopDistPct=%.4f * %dx = %.4f exceeds %.2f single-trade margin loss cap",
			stopDistPct, lever, stopDistPct*float64(lever), contracts.MaxSingleMarginLossPct,
		)
	}
	liqPx := computeSimLiqPx(plan.LimitPx, isLong, lever)
	liqDistPx := math.Abs(plan.LimitPx - liqPx)
	if stopDistPx <= 0 || (liqDistPx/stopDistPx) < contracts.MinLiqSafetyRatio-1e-6 {
		ratio := 0.0
		if stopDistPx > 0 {
			ratio = liqDistPx / stopDistPx
		}
		return nil, fmt.Errorf(
			"BLOCKED [LIQ_SAFETY_FLOOR_BREACH]: liqSafetyRatio=%.3f < %.2f at %dx isolated leverage",
			ratio, contracts.MinLiqSafetyRatio, lever,
		)
	}

	clOrdId, err = ensureValidClOrdId(clOrdId, "v9o")
	if err != nil {
		return nil, err
	}

	qtyVal, szStr := formatContractsFloor(instId, plan.Contracts)
	spec := specFor(instId)
	if qtyVal < spec.minSz-1e-12 {
		return nil, fmt.Errorf("OpenPosition(%s): contracts %v below minSz %v", instId, qtyVal, spec.minSz)
	}

	if err := a.ensureLeverageLocked(ctx, instId, lever); err != nil {
		return nil, err
	}

	if a.IsSimMode() {
		return a.openSimPositionLocked(instId, isLong, closeSide, qtyVal, lever, plan, clOrdId)
	}

	pxStr := formatPrice(instId, plan.LimitPx)
	slStr := formatPrice(instId, plan.SlPx)

	baseArgs := []string{
		"swap", "place",
		"--instId", instId,
		"--side", okxOpenSide,
		"--ordType", "limit",
		"--sz", szStr,
		"--px", pxStr,
		"--tdMode", "isolated",
		"--clOrdId", clOrdId,
		"--slTriggerPx", slStr,
		"--slOrdPx=-1",
		"--slTriggerPxType", "mark",
	}
	placeArgs := append([]string{}, baseArgs...)
	hasTp := plan.TpPx != nil && *plan.TpPx > 0
	if hasTp {
		tpStr := formatPrice(instId, *plan.TpPx)
		placeArgs = append(placeArgs,
			"--tpTriggerPx", tpStr,
			"--tpOrdPx=-1",
			"--tpTriggerPxType", "mark",
		)
	}

	placeRows, placeErr := a.runCliSlice(ctx, true, placeArgs...)
	sCode, sMsg := firstRowStatus(placeRows)
	if hasTp && (isNonFatalTpCode(sCode) || (placeErr != nil && isNonFatalTpErrText(placeErr.Error()))) {
		clOrdId, _ = ensureValidClOrdId("", "v9o")
		retryArgs := make([]string, len(baseArgs))
		copy(retryArgs, baseArgs)
		for i := 0; i+1 < len(retryArgs); i++ {
			if retryArgs[i] == "--clOrdId" {
				retryArgs[i+1] = clOrdId
			}
		}
		placeRows, placeErr = a.runCliSlice(ctx, true, retryArgs...)
	}
	if placeErr != nil {
		return nil, fmt.Errorf("OpenPosition(%s) place failed: %w", instId, placeErr)
	}
	if err := checkFirstRowSCode(placeRows, "swap place"); err != nil {
		return nil, fmt.Errorf("OpenPosition(%s): %w (%s)", instId, err, sMsg)
	}

	ordId := asString(placeRows[0]["ordId"])
	if retCl := asString(placeRows[0]["clOrdId"]); retCl != "" {
		clOrdId = retCl
	}

	var ordRow map[string]any
	state := "live"
	var fillPx, fillSz float64
	waits := []time.Duration{60 * time.Millisecond, 200 * time.Millisecond, 400 * time.Millisecond}
	for attempt := 0; attempt < len(waits); attempt++ {
		select {
		case <-time.After(waits[attempt]):
		case <-ctx.Done():
		}
		getArgs := []string{"swap", "get", "--instId", instId}
		if ordId != "" {
			getArgs = append(getArgs, "--ordId", ordId)
		} else {
			getArgs = append(getArgs, "--clOrdId", clOrdId)
		}
		getRows, err := a.runCliSlice(ctx, false, getArgs...)
		if err == nil && len(getRows) > 0 {
			ordRow = getRows[0]
			if ordId == "" {
				ordId = asString(ordRow["ordId"])
			}
			state = strings.ToLower(strings.TrimSpace(asString(ordRow["state"])))
			fillPx = asFloat(ordRow["avgPx"])
			if fillPx <= 0 {
				fillPx = asFloat(ordRow["fillPx"])
			}
			fillSz = asFloat(ordRow["accFillSz"])
			if fillSz <= 0 {
				fillSz = asFloat(ordRow["fillSz"])
			}
			if state == "filled" || state == "canceled" || state == "cancelled" {
				break
			}
		}
	}

	var algoIds []string
	algoRows, algoErr := a.runCliSlice(ctx, false, "swap", "algo", "orders", "--instId", instId, "--ordType", "conditional")
	if algoErr == nil {
		for _, ao := range filterProtectiveSlAlgos(algoRows, instId, closeSide) {
			if id := asString(ao["algoId"]); id != "" {
				algoIds = append(algoIds, id)
			}
		}
	}
	if len(algoIds) == 0 && ordRow != nil {
		if attached, ok := ordRow["attachAlgoOrds"].([]any); ok {
			for _, item := range attached {
				if m, ok := item.(map[string]any); ok {
					if id := asString(m["attachAlgoId"]); id != "" {
						algoIds = append(algoIds, id)
					}
				}
			}
		}
	}
	primaryAlgoId := ""
	if len(algoIds) > 0 {
		primaryAlgoId = algoIds[0]
	}

	return &OrderReceipt{
		ClOrdId: clOrdId,
		OrdId:   ordId,
		AlgoId:  primaryAlgoId,
		AlgoIds: algoIds,
		FillPx:  fillPx,
		FillSz:  fillSz,
		State:   state,
		Raw: map[string]any{
			"place": placeRows,
			"order": ordRow,
		},
	}, nil
}

// MoveSl is the V10 multi-child SL synchronizer alias (`SyncPositionSl`), updating ALL live mark-price child SL
// algo orders for `(instId, closingSide)` synchronously to `newSlPx` and returning all synced `algoIds`.
func (a *Adapter) MoveSl(
	ctx context.Context,
	instId string,
	side string,
	algoIds []string,
	sz float64,
	newSlPx float64,
) ([]string, error) {
	return a.SyncPositionSl(ctx, instId, side, algoIds, sz, newSlPx)
}

// SyncPositionSl queries all live mark-price SL algo orders for `(instId, closingSide)` and synchronously updates
// every child SL tranche to `newSlPx`. If any split child amend fails or has a coverage gap, it atomically places
// replacement mark-price SL coverage FIRST and cancels stale old child SLs ONLY AFTER confirming
// `sum(liveSlSz at newSlPx) >= abs(pos) * 0.999`. Returns all synced live `algoIds`.
func (a *Adapter) SyncPositionSl(
	ctx context.Context,
	instId string,
	side string,
	algoIds []string,
	sz float64,
	newSlPx float64,
) ([]string, error) {
	a.execMu.Lock()
	defer a.execMu.Unlock()

	if err := a.checkWriteAllowed(); err != nil {
		return nil, err
	}
	instId = normalizeInstId(instId)
	if instId == "" || math.IsNaN(newSlPx) || math.IsInf(newSlPx, 0) || newSlPx <= 0 {
		return nil, fmt.Errorf("SyncPositionSl: invalid instId=%q or newSlPx=%v", instId, newSlPx)
	}
	closeSide, err := closingOrderSide(side)
	if err != nil {
		return nil, err
	}

	liveSignedPos, liveMarkPx, liveLiqPx, posErr := a.exchGetLivePositionLocked(ctx, instId)
	if posErr != nil {
		return nil, fmt.Errorf("SyncPositionSl(%s) verify position failed: %w", instId, posErr)
	}
	liveAbsPos := math.Abs(liveSignedPos)
	if liveAbsPos <= 1e-12 {
		return nil, fmt.Errorf("SyncPositionSl(%s): no open position verified on exchange", instId)
	}
	actualCloseSide := "sell"
	if liveSignedPos < 0 {
		actualCloseSide = "buy"
	}
	if closeSide != "" && closeSide != actualCloseSide {
		return nil, fmt.Errorf("SyncPositionSl(%s): side %q mismatches live position closeSide %q", instId, side, actualCloseSide)
	}
	closeSide = actualCloseSide
	targetSz := liveAbsPos

	if liveMarkPx <= 0 {
		if q, qErr := a.FetchOrderBook(ctx, instId, 5); qErr == nil && q.MarkPx > 0 {
			liveMarkPx = q.MarkPx
		}
	}
	if liveMarkPx <= 0 {
		return nil, fmt.Errorf("BLOCKED [MISSING_MARK_PX]: SyncPositionSl(%s) requires positive live markPx", instId)
	}

	spec := specFor(instId)
	quantizedSlPx, newSlStr := quantizePrice(instId, newSlPx)
	if quantizedSlPx <= 0 {
		return nil, fmt.Errorf("SyncPositionSl(%s): quantized newSlPx <= 0 from %v", instId, newSlPx)
	}

	// Ensure SL is strictly on the protective side of live mark price and never past isolated liquidation price.
	if err := verifySlVsMarkAndLiq(closeSide, quantizedSlPx, liveMarkPx, liveLiqPx, spec.tickSz); err != nil {
		return nil, err
	}

	liveAlgos, listErr := a.exchListProtectiveSlAlgosLocked(ctx, instId, closeSide)
	if listErr != nil {
		return nil, fmt.Errorf("SyncPositionSl(%s) query live protective SL algos failed: %w", instId, listErr)
	}
	_ = algoIds // All live protective SL algos for (instId, closeSide) are synchronized together so zero children lag behind.

	// Strict monotonicity check across EVERY live child SL tranche: never widen any child stop!
	if err := checkSlMonotonicity(closeSide, quantizedSlPx, spec.tickSz, liveAlgos); err != nil {
		return nil, err
	}

	_, targetSzStr := formatContractsFloor(instId, targetSz)
	staleOldIds := make([]string, 0)
	amendedCoverage := 0.0

	// Synchronously amend EVERY child SL tranche to newSlPx (keeping each split child's exact sz).
	for _, ao := range liveAlgos {
		cid := strings.TrimSpace(asString(ao["algoId"]))
		if cid == "" {
			continue
		}
		isFullFrac := asFloat(ao["closeFraction"]) >= 0.999
		cSz := asFloat(ao["sz"])
		effSz := cSz
		if isFullFrac || (effSz <= 0 && len(liveAlgos) == 1) {
			effSz = targetSz
		}

		curSl := asFloat(ao["slTriggerPx"])
		needResizeSingle := len(liveAlgos) == 1 && !isFullFrac && math.Abs(cSz-targetSz) > 1e-9
		if math.Abs(curSl-quantizedSlPx) <= 0.25*spec.tickSz+1e-9 && !needResizeSingle {
			amendedCoverage += effSz
			continue
		}

		newSzOpt := ""
		if needResizeSingle {
			newSzOpt = targetSzStr
		}

		_, amendErr := a.exchAmendSlAlgoLocked(ctx, instId, cid, newSlStr, newSzOpt)
		if errors.Is(amendErr, errWriteBlocked) {
			return nil, amendErr
		}
		if amendErr == nil {
			if needResizeSingle {
				effSz = targetSz
			}
			amendedCoverage += effSz
		} else {
			// Keep stale child alive until replacement coverage at newSlPx is confirmed below!
			staleOldIds = append(staleOldIds, cid)
		}
	}

	// If no live child SL existed, or one/more child amends failed, or total amended coverage < 100% of targetSz:
	// Atomically place replacement mark-price SL covering the exact deficit FIRST (zero unprotected window!).
	if amendedCoverage < targetSz*0.999 {
		deficit := targetSz - amendedCoverage
		qDeficit, _ := formatContractsFloor(instId, deficit)
		if qDeficit < spec.minSz {
			qDeficit = math.Min(targetSz, spec.minSz)
		}
		if amendedCoverage <= 1e-9 {
			qDeficit = targetSz
		}
		if _, placeErr := a.exchPlaceSlAlgoLocked(ctx, instId, closeSide, qDeficit, quantizedSlPx); placeErr != nil {
			return nil, fmt.Errorf("SyncPositionSl(%s) atomic deficit SL placement failed: %w", instId, placeErr)
		}
	}

	// Re-query live protective SL algos to confirm >= 100% contract coverage AT newSlPx BEFORE canceling any stale child!
	postAlgos, postErr := a.exchListProtectiveSlAlgosLocked(ctx, instId, closeSide)
	if postErr != nil {
		return nil, fmt.Errorf("SyncPositionSl(%s) post-sync coverage verification failed: %w", instId, postErr)
	}
	if err := checkSlMonotonicity(closeSide, quantizedSlPx, spec.tickSz, postAlgos); err != nil {
		return nil, err
	}

	staleSet := make(map[string]bool, len(staleOldIds))
	for _, id := range staleOldIds {
		staleSet[id] = true
	}

	confirmedNewCoverage := 0.0
	syncedIds := make([]string, 0, len(postAlgos))
	type liveSyncedEntry struct {
		id  string
		sz  float64
		all bool
	}
	var syncedEntries []liveSyncedEntry

	for _, ao := range postAlgos {
		aid := strings.TrimSpace(asString(ao["algoId"]))
		if aid == "" {
			continue
		}
		slPx := asFloat(ao["slTriggerPx"])
		isAtNewSl := math.Abs(slPx-quantizedSlPx) <= 0.5*spec.tickSz+1e-9
		if isAtNewSl && !staleSet[aid] {
			isFull := asFloat(ao["closeFraction"]) >= 0.999
			cSz := asFloat(ao["sz"])
			if isFull || cSz <= 0 {
				cSz = targetSz
			}
			confirmedNewCoverage += cSz
			syncedIds = append(syncedIds, aid)
			syncedEntries = append(syncedEntries, liveSyncedEntry{id: aid, sz: cSz, all: isFull})
		} else if !isAtNewSl {
			staleSet[aid] = true
		}
	}

	if confirmedNewCoverage < targetSz*0.999 {
		return nil, fmt.Errorf(
			"SyncPositionSl(%s): refused to cancel prior SL because confirmed coverage at %s is %.6g < live position %.6g",
			instId, newSlStr, confirmedNewCoverage, targetSz,
		)
	}

	// Coverage at newSlPx is >= 100% confirmed -> now safely cancel any stale old child SL orders.
	for oldId := range staleSet {
		if err := a.exchCancelSlAlgoLocked(ctx, instId, oldId); errors.Is(err, errWriteBlocked) {
			return nil, err
		}
	}

	// If a single 100%-coverage order exists alongside redundant overflow duplicates, prune strictly redundant extras
	// ONLY while keeping remaining coverage >= targetSz * 0.999 (never touches needed multi-child split tranches!).
	if len(syncedEntries) > 1 && confirmedNewCoverage > targetSz+spec.lotSz*0.5 {
		remCov := confirmedNewCoverage
		kept := make([]string, 0, len(syncedEntries))
		for _, ent := range syncedEntries {
			if len(kept) > 0 && (remCov-ent.sz) >= targetSz*0.999 {
				if err := a.exchCancelSlAlgoLocked(ctx, instId, ent.id); errors.Is(err, errWriteBlocked) {
					return nil, err
				}
				remCov -= ent.sz
				continue
			}
			kept = append(kept, ent.id)
		}
		syncedIds = kept
	}

	return syncedIds, nil
}

// MoveStopLoss synchronizes ALL live mark-price child SL orders for `(instId, side)` to `newSlPx`
// and returns comma-joined synced `algoIds` (backward-compatible string signature).
func (a *Adapter) MoveStopLoss(ctx context.Context, instId string, side string, algoId string, sz float64, newSlPx float64) (string, error) {
	ids, err := a.SyncPositionSl(ctx, instId, side, splitAlgoIds(algoId), sz, newSlPx)
	if err != nil {
		return "", err
	}
	return strings.Join(ids, ","), nil
}

// PlaceProtectiveSl places a reduce-only isolated conditional mark-price hard stop-loss covering sz contracts.
func (a *Adapter) PlaceProtectiveSl(ctx context.Context, instId string, side string, sz float64, slPx float64) (string, error) {
	a.execMu.Lock()
	defer a.execMu.Unlock()

	if err := a.checkWriteAllowed(); err != nil {
		return "", err
	}
	instId = normalizeInstId(instId)
	closeSide, err := closingOrderSide(side)
	if err != nil {
		return "", err
	}
	qSlPx, _ := quantizePrice(instId, slPx)
	if qSlPx <= 0 {
		return "", fmt.Errorf("PlaceProtectiveSl(%s): invalid slPx=%v", instId, slPx)
	}
	liveSignedPos, liveMarkPx, liveLiqPx, posErr := a.exchGetLivePositionLocked(ctx, instId)
	if posErr != nil {
		return "", fmt.Errorf("PlaceProtectiveSl(%s) verify position failed: %w", instId, posErr)
	}
	liveAbsPos := math.Abs(liveSignedPos)
	if liveAbsPos <= 1e-12 {
		return "", fmt.Errorf("PlaceProtectiveSl(%s): no open position verified on exchange", instId)
	}
	actualCloseSide := "sell"
	if liveSignedPos < 0 {
		actualCloseSide = "buy"
	}
	if closeSide != "" && closeSide != actualCloseSide {
		return "", fmt.Errorf("PlaceProtectiveSl(%s): side %q mismatches live position closeSide %q", instId, side, actualCloseSide)
	}
	closeSide = actualCloseSide
	if liveMarkPx <= 0 {
		if q, qErr := a.FetchOrderBook(ctx, instId, 5); qErr == nil && q.MarkPx > 0 {
			liveMarkPx = q.MarkPx
		}
	}
	if liveMarkPx <= 0 {
		return "", fmt.Errorf("BLOCKED [MISSING_MARK_PX]: PlaceProtectiveSl(%s) requires positive live markPx", instId)
	}
	spec := specFor(instId)
	if err := verifySlVsMarkAndLiq(closeSide, qSlPx, liveMarkPx, liveLiqPx, spec.tickSz); err != nil {
		return "", err
	}
	liveAlgos, listErr := a.exchListProtectiveSlAlgosLocked(ctx, instId, closeSide)
	if listErr != nil {
		return "", fmt.Errorf("PlaceProtectiveSl(%s) query live protective SL algos failed: %w", instId, listErr)
	}
	if err := checkSlMonotonicity(closeSide, qSlPx, spec.tickSz, liveAlgos); err != nil {
		return "", err
	}
	effSz := sz
	if effSz <= 0 || effSz > liveAbsPos {
		effSz = liveAbsPos
	}
	return a.exchPlaceSlAlgoLocked(ctx, instId, closeSide, effSz, slPx)
}

// ClosePosition enforces V10 Section 3.2's hard ban on midway partial reductions (`0 < closeFraction < 1.0`),
// while executing `100%` `FullClose` (`closeFraction == 1.0` or `0` default) fail-open.
func (a *Adapter) ClosePosition(ctx context.Context, instId string, posSide string, closeFraction float64) (*OrderReceipt, error) {
	if math.IsNaN(closeFraction) || math.IsInf(closeFraction, 0) || closeFraction < 0 || closeFraction > 1.0+1e-6 {
		return nil, fmt.Errorf("ClosePosition(%s): invalid closeFraction=%v (must be 1.0 for 100%% FullClose)", instId, closeFraction)
	}
	if closeFraction > 0 && closeFraction < 1.0-1e-6 {
		return nil, fmt.Errorf(
			"BLOCKED [PARTIAL_CLOSE_FORBIDDEN]: V10 Section 3.2 prohibits midway partial position reduction (closeFraction=%.4f); only 100%% FullClose is permitted",
			closeFraction,
		)
	}
	return a.CloseOrReducePosition(ctx, instId, posSide, 0)
}

// CloseOrReducePosition executes a fail-open reduce-only isolated market `100%` FullClose for verified live contracts,
// and REJECTS any midway partial position reduction (`0 < closeSz < liveAbsPos * 0.999`) per V10 Section 3.2.
func (a *Adapter) CloseOrReducePosition(ctx context.Context, instId string, posSide string, closeSz float64) (*OrderReceipt, error) {
	a.execMu.Lock()
	defer a.execMu.Unlock()

	if err := a.checkWriteAllowed(); err != nil {
		return nil, err
	}
	instId = normalizeInstId(instId)
	if instId == "" {
		return nil, errors.New("CloseOrReducePosition: empty instId")
	}
	if math.IsNaN(closeSz) || math.IsInf(closeSz, 0) || closeSz < 0 {
		return nil, fmt.Errorf("CloseOrReducePosition(%s): invalid closeSz=%v", instId, closeSz)
	}

	liveSignedPos, _, _, err := a.exchGetLivePositionLocked(ctx, instId)
	if err != nil {
		return nil, fmt.Errorf("CloseOrReducePosition(%s) verify position: %w", instId, err)
	}

	liveAbsPos := math.Abs(liveSignedPos)
	if liveAbsPos == 0 {
		return nil, fmt.Errorf("CloseOrReducePosition(%s): no open position on exchange", instId)
	}

	liveDir := "long"
	closeOrderSide := "sell"
	if liveSignedPos < 0 {
		liveDir = "short"
		closeOrderSide = "buy"
	}
	if trimmedSide := strings.ToLower(strings.TrimSpace(posSide)); trimmedSide != "" && trimmedSide != "net" {
		if (trimmedSide == "long" || trimmedSide == "short") && trimmedSide != liveDir {
			return nil, fmt.Errorf("CloseOrReducePosition(%s): claimed posSide %q mismatches live %q", instId, posSide, liveDir)
		}
	}

	// HARD BAN ON MIDWAY PARTIAL POSITION REDUCTION (V10 Section 3.2 & Acceptance 2):
	// Reject any `0 < closeFraction < 1.0` attempt while keeping 100% FullClose fail-open.
	if closeSz > 0 && closeSz < liveAbsPos*0.999 {
		frac := closeSz / liveAbsPos
		return nil, fmt.Errorf(
			"BLOCKED [PARTIAL_CLOSE_FORBIDDEN]: V10 Section 3.2 prohibits midway partial position reduction (closeSz=%v < livePos=%v, closeFraction=%.4f); only 100%% FullClose is permitted",
			closeSz, liveAbsPos, frac,
		)
	}

	effSz := liveAbsPos
	clOrdId, _ := ensureValidClOrdId("", "v9x")

	if a.IsSimMode() {
		return a.closeSimPositionLocked(instId, closeOrderSide, clOrdId)
	}

	_, szStr := formatContractsFloor(instId, effSz)
	placeRows, placeErr := a.runCliSlice(ctx, true,
		"swap", "place",
		"--instId", instId,
		"--side", closeOrderSide,
		"--ordType", "market",
		"--sz", szStr,
		"--tdMode", "isolated",
		"--reduceOnly",
		"--clOrdId", clOrdId,
	)
	if errors.Is(placeErr, errWriteBlocked) {
		return nil, placeErr
	}
	if placeErr != nil || checkFirstRowSCode(placeRows, "swap place") != nil {
		// Fail-open emergency native closePosition fallback for 100% FullClose (auto-cancels child algos too).
		closeRows, closeErr := a.runCliSlice(ctx, true,
			"swap", "close",
			"--instId", instId,
			"--mgnMode", "isolated",
			"--autoCxl",
		)
		if closeErr != nil {
			return nil, fmt.Errorf("CloseOrReducePosition(%s) market & close fallback failed: %w", instId, closeErr)
		}
		return &OrderReceipt{
			ClOrdId: clOrdId,
			FillSz:  liveAbsPos,
			State:   "filled",
			Raw:     closeRows,
		}, nil
	}

	ordId := asString(placeRows[0]["ordId"])
	var fillPx, fillSz float64
	state := "filled"
	var ordRow map[string]any

	select {
	case <-time.After(120 * time.Millisecond):
	case <-ctx.Done():
	}
	if ordId != "" {
		if getRows, getErr := a.runCliSlice(ctx, false, "swap", "get", "--instId", instId, "--ordId", ordId); getErr == nil && len(getRows) > 0 {
			ordRow = getRows[0]
			if st := strings.ToLower(strings.TrimSpace(asString(ordRow["state"]))); st != "" {
				state = st
			}
			fillPx = asFloat(ordRow["avgPx"])
			if fillPx <= 0 {
				fillPx = asFloat(ordRow["fillPx"])
			}
			fillSz = asFloat(ordRow["accFillSz"])
			if fillSz <= 0 {
				fillSz = asFloat(ordRow["fillSz"])
			}
		}
	}
	if fillSz <= 0 {
		fillSz = effSz
	}

	// Best-effort cleanup of any lingering standalone conditional SL child algos after 100% full close.
	if liveAlgos, aErr := a.exchListProtectiveSlAlgosLocked(ctx, instId, closeOrderSide); aErr == nil {
		for _, ao := range liveAlgos {
			if aid := asString(ao["algoId"]); aid != "" {
				_ = a.exchCancelSlAlgoLocked(ctx, instId, aid)
			}
		}
	}

	return &OrderReceipt{
		ClOrdId: clOrdId,
		OrdId:   ordId,
		FillPx:  fillPx,
		FillSz:  fillSz,
		State:   state,
		Raw: map[string]any{
			"place": placeRows,
			"order": ordRow,
		},
	}, nil
}

// --- Unified Live / Sim Exchange Primitives (called under a.execMu) ---

func checkSlMonotonicity(closeSide string, quantizedSlPx, tickSz float64, liveAlgos []map[string]any) error {
	for _, ao := range liveAlgos {
		curSl := asFloat(ao["slTriggerPx"])
		if curSl > 0 {
			if closeSide == "sell" && quantizedSlPx < curSl-0.5*tickSz-1e-9 {
				return fmt.Errorf("BLOCKED [SL_RELAXATION_BLOCKED]: long SL %v widens existing child SL %v (algoId=%s)", quantizedSlPx, curSl, asString(ao["algoId"]))
			}
			if closeSide == "buy" && quantizedSlPx > curSl+0.5*tickSz+1e-9 {
				return fmt.Errorf("BLOCKED [SL_RELAXATION_BLOCKED]: short SL %v widens existing child SL %v (algoId=%s)", quantizedSlPx, curSl, asString(ao["algoId"]))
			}
		}
	}
	return nil
}

func verifySlVsMarkAndLiq(closeSide string, quantizedSlPx, liveMarkPx, liveLiqPx, tickSz float64) error {
	if liveMarkPx > 0 {
		if closeSide == "sell" && quantizedSlPx >= liveMarkPx-0.5*tickSz {
			return fmt.Errorf("BLOCKED [INVALID_SL_SIDE_OF_MARK]: long SL %v must be below markPx %v", quantizedSlPx, liveMarkPx)
		}
		if closeSide == "buy" && quantizedSlPx <= liveMarkPx+0.5*tickSz {
			return fmt.Errorf("BLOCKED [INVALID_SL_SIDE_OF_MARK]: short SL %v must be above markPx %v", quantizedSlPx, liveMarkPx)
		}
	}
	if liveLiqPx > 0 {
		if closeSide == "sell" && (liveMarkPx <= 0 || liveMarkPx > liveLiqPx+2.0*tickSz) && quantizedSlPx <= liveLiqPx+0.5*tickSz {
			return fmt.Errorf("BLOCKED [SL_PAST_LIQ_PX]: long SL %v cannot sit at or below isolated liqPx %v", quantizedSlPx, liveLiqPx)
		}
		if closeSide == "buy" && (liveMarkPx <= 0 || liveMarkPx < liveLiqPx-2.0*tickSz) && quantizedSlPx >= liveLiqPx-0.5*tickSz {
			return fmt.Errorf("BLOCKED [SL_PAST_LIQ_PX]: short SL %v cannot sit at or above isolated liqPx %v", quantizedSlPx, liveLiqPx)
		}
	}
	return nil
}

func (a *Adapter) exchGetLivePositionLocked(ctx context.Context, instId string) (signedPos float64, markPx float64, liqPx float64, err error) {
	if a.IsSimMode() {
		a.sim.mu.Lock()
		defer a.sim.mu.Unlock()
		p, ok := a.sim.positions[instId]
		if !ok || p.Contracts <= 0 {
			return 0, 0, 0, nil
		}
		q := a.simResolveQuoteLocked(instId, p.MarkPx)
		mPx := q.MarkPx
		if mPx <= 0 {
			mPx = p.EntryPx
		}
		if p.Side == "short" {
			return -p.Contracts, mPx, p.LiqPx, nil
		}
		return p.Contracts, mPx, p.LiqPx, nil
	}

	posRows, err := a.runCliSlice(ctx, false, "swap", "positions", instId)
	if err != nil {
		return 0, 0, 0, err
	}
	for _, p := range posRows {
		if asString(p["instId"]) == instId {
			q := asFloat(p["pos"])
			if math.Abs(q) > 1e-12 {
				posSide := strings.ToLower(strings.TrimSpace(asString(p["posSide"])))
				if posSide == "short" && q > 0 {
					q = -q
				}
				return q, asFloat(p["markPx"]), asFloat(p["liqPx"]), nil
			}
		}
	}
	return 0, 0, 0, nil
}

func (a *Adapter) exchListProtectiveSlAlgosLocked(ctx context.Context, instId string, closeSide string) ([]map[string]any, error) {
	if a.IsSimMode() {
		a.sim.mu.Lock()
		defer a.sim.mu.Unlock()
		rows := make([]map[string]any, 0, len(a.sim.algos))
		for _, ao := range a.sim.algos {
			if ao.State == "live" && ao.InstId == instId {
				rows = append(rows, simAlgoToMap(ao))
			}
		}
		return filterProtectiveSlAlgos(rows, instId, closeSide), nil
	}

	algoRows, err := a.runCliSlice(ctx, false, "swap", "algo", "orders", "--instId", instId, "--ordType", "conditional")
	if err != nil {
		return nil, err
	}
	return filterProtectiveSlAlgos(algoRows, instId, closeSide), nil
}

func (a *Adapter) exchAmendSlAlgoLocked(ctx context.Context, instId string, algoId string, newSlStr string, newSzOpt string) (string, error) {
	if a.IsSimMode() {
		a.sim.mu.Lock()
		defer a.sim.mu.Unlock()
		if a.sim.failAmendAlgoIds[algoId] {
			return "", fmt.Errorf("sim injected amend failure for algoId=%s", algoId)
		}
		newSlVal, err := strconv.ParseFloat(newSlStr, 64)
		if err != nil || newSlVal <= 0 {
			return "", fmt.Errorf("sim amend invalid newSlTriggerPx %q", newSlStr)
		}
		for _, ao := range a.sim.algos {
			if ao.AlgoId == algoId && ao.InstId == instId && ao.State == "live" {
				ao.SlTriggerPx = newSlVal
				ao.SlOrdPx = "-1"
				ao.SlTriggerPxType = "mark"
				if newSzOpt != "" {
					if szV, sErr := strconv.ParseFloat(newSzOpt, 64); sErr == nil && szV > 0 {
						ao.Sz = szV
					}
				}
				ao.UTimeMs = time.Now().UnixMilli()
				a.sim.saveToDiskLocked()
				return ao.AlgoId, nil
			}
		}
		return "", fmt.Errorf("sim amend: live algoId %s not found on %s", algoId, instId)
	}

	amendArgs := []string{
		"swap", "algo", "amend",
		"--instId", instId,
		"--algoId", algoId,
		"--newSlTriggerPx", newSlStr,
		"--newSlOrdPx=-1",
	}
	if newSzOpt != "" {
		amendArgs = append(amendArgs, "--newSz", newSzOpt)
	}
	amendRows, amendErr := a.runCliSlice(ctx, true, amendArgs...)
	if amendErr != nil {
		return "", amendErr
	}
	if err := checkFirstRowSCode(amendRows, "swap algo amend"); err != nil {
		return "", err
	}
	retId := strings.TrimSpace(asString(amendRows[0]["algoId"]))
	if retId == "" {
		retId = algoId
	}
	return retId, nil
}

func (a *Adapter) exchPlaceSlAlgoLocked(ctx context.Context, instId string, closeSide string, sz float64, slPx float64) (string, error) {
	if instId == "" || sz <= 0 || slPx <= 0 {
		return "", fmt.Errorf("PlaceProtectiveSl: invalid args instId=%q sz=%v slPx=%v", instId, sz, slPx)
	}
	qtyVal, szStr := formatContractsFloor(instId, sz)
	if qtyVal <= 0 {
		return "", fmt.Errorf("PlaceProtectiveSl(%s): quantized sz <= 0 from %v", instId, sz)
	}
	qSlPx, slStr := quantizePrice(instId, slPx)

	if a.IsSimMode() {
		nowMs := time.Now().UnixMilli()
		a.sim.mu.Lock()
		defer a.sim.mu.Unlock()
		aid := a.sim.nextIDLocked("sim_algo")
		a.sim.algos = append(a.sim.algos, &simAlgoOrder{
			AlgoId:          aid,
			InstId:          instId,
			Side:            closeSide,
			OrdType:         "conditional",
			Sz:              qtyVal,
			SlTriggerPx:     qSlPx,
			SlOrdPx:         "-1",
			SlTriggerPxType: "mark",
			ReduceOnly:      true,
			State:           "live",
			CTimeMs:         nowMs,
			UTimeMs:         nowMs,
		})
		a.sim.saveToDiskLocked()
		return aid, nil
	}

	rows, err := a.runCliSlice(ctx, true,
		"swap", "algo", "place",
		"--instId", instId,
		"--side", closeSide,
		"--ordType", "conditional",
		"--sz", szStr,
		"--tdMode", "isolated",
		"--reduceOnly",
		"--slTriggerPx", slStr,
		"--slOrdPx=-1",
		"--slTriggerPxType", "mark",
	)
	if err != nil {
		return "", fmt.Errorf("PlaceProtectiveSl(%s): %w", instId, err)
	}
	if err := checkFirstRowSCode(rows, "swap algo place"); err != nil {
		return "", err
	}
	algoId := asString(rows[0]["algoId"])
	if algoId == "" {
		return "", errors.New("PlaceProtectiveSl: empty algoId returned by OKX")
	}
	return algoId, nil
}

func (a *Adapter) exchCancelSlAlgoLocked(ctx context.Context, instId string, algoId string) error {
	if algoId == "" {
		return nil
	}
	if a.IsSimMode() {
		a.sim.mu.Lock()
		defer a.sim.mu.Unlock()
		for _, ao := range a.sim.algos {
			if ao.AlgoId == algoId && ao.InstId == instId && ao.State == "live" {
				ao.State = "canceled"
				ao.UTimeMs = time.Now().UnixMilli()
			}
		}
		a.sim.saveToDiskLocked()
		return nil
	}
	_, err := a.runCliSlice(ctx, true, "swap", "algo", "cancel", "--instId", instId, "--algoId", algoId)
	return err
}

// --- Sim Exchange Implementation Helpers ---

func (a *Adapter) ensureSimCashInitializedLocked() {
	if a.sim.cashInitialized && a.sim.cashUsdt > 0 {
		return
	}
	// Seed simulated account equity from local state files if present, else clean 1000 USDT sandbox balance.
	seedEq := 0.0
	if raw, err := os.ReadFile(filepath.Join(a.v9StateDir, "ledger_meta.json")); err == nil {
		var m struct {
			LastTotalEqUsd float64 `json:"lastTotalEqUsd"`
		}
		if json.Unmarshal(raw, &m) == nil && m.LastTotalEqUsd > 0 {
			seedEq = m.LastTotalEqUsd
		}
	}
	if seedEq <= 0 {
		if raw, err := os.ReadFile(filepath.Join(a.stateDir, "nav_ledger.json")); err == nil {
			var nl struct {
				LastTotalEqUsd float64 `json:"lastTotalEqUsd"`
			}
			if json.Unmarshal(raw, &nl) == nil && nl.LastTotalEqUsd > 0 {
				seedEq = nl.LastTotalEqUsd
			}
		}
	}
	if seedEq <= 0 {
		if raw, err := os.ReadFile(filepath.Join(a.stateDir, "portfolio.json")); err == nil {
			var pf struct {
				Current struct {
					TotalEqUsd float64 `json:"totalEqUsd"`
					EquityUsdt float64 `json:"equityUsdt"`
				} `json:"current"`
			}
			if json.Unmarshal(raw, &pf) == nil {
				if pf.Current.TotalEqUsd > 0 {
					seedEq = pf.Current.TotalEqUsd
				} else if pf.Current.EquityUsdt > 0 {
					seedEq = pf.Current.EquityUsdt
				}
			}
		}
	}
	if seedEq <= 0 {
		seedEq = 1000.0
	}
	bootstrapUpl := 0.0
	if len(a.sim.positions) == 0 && len(a.sim.fills) == 0 && a.positionsPath != "" {
		bootstrapUpl = a.bootstrapSimPositionsLocked(a.positionsPath)
	}
	a.sim.cashUsdt = math.Max(1.0, seedEq-bootstrapUpl)
	a.sim.cashInitialized = true
	a.sim.saveToDiskLocked()
}

func (a *Adapter) bootstrapSimPositionsLocked(posPath string) float64 {
	raw, err := os.ReadFile(posPath)
	if err != nil || len(bytes.TrimSpace(raw)) == 0 {
		return 0
	}
	trimmed := bytes.TrimSpace(raw)
	var list []contracts.TrackedPosition
	if trimmed[0] == '[' {
		if json.Unmarshal(trimmed, &list) != nil {
			return 0
		}
	} else {
		var wrap struct {
			Positions []contracts.TrackedPosition `json:"positions"`
		}
		if json.Unmarshal(trimmed, &wrap) != nil {
			return 0
		}
		list = wrap.Positions
	}

	nowMs := time.Now().UnixMilli()
	totalUpl := 0.0
	for _, tp := range list {
		instId := normalizeInstId(tp.InstId)
		if instId == "" || tp.Contracts <= 0 || tp.EntryPx <= 0 {
			continue
		}
		spec := specFor(instId)
		isLong := strings.ToLower(strings.TrimSpace(tp.Side)) != "short"
		posDir := "long"
		closeSide := "sell"
		sign := 1.0
		if !isLong {
			posDir = "short"
			closeSide = "buy"
			sign = -1.0
		}
		lever := tp.Leverage
		if lever <= 0 || lever > maxStandardLev {
			lever = a.defaultLev
		}
		markPx := tp.MarkPx
		if diskQ, ok := a.readLiveMarketQuoteFromDisk(instId); ok && diskQ.MarkPx > 0 {
			markPx = diskQ.MarkPx
		}
		if markPx <= 0 {
			markPx = tp.EntryPx
		}
		notional := tp.Contracts * spec.ctVal * tp.EntryPx
		marginUsd := tp.MarginUsd
		if marginUsd <= 0 {
			marginUsd = notional / float64(maxInt(1, lever))
		}
		liqPx := tp.LiqPx
		if liqPx <= 0 {
			liqPx = computeSimLiqPx(tp.EntryPx, isLong, lever)
		}
		openedAt := tp.OpenedAtMs
		if openedAt <= 0 {
			openedAt = nowMs
		}

		a.sim.positions[instId] = &simPosition{
			InstId:     instId,
			Side:       posDir,
			Contracts:  tp.Contracts,
			EntryPx:    tp.EntryPx,
			MarkPx:     markPx,
			Leverage:   lever,
			MarginUsd:  marginUsd,
			LiqPx:      liqPx,
			OpenedAtMs: openedAt,
			UpdatedAt:  nowMs,
		}
		totalUpl += sign * (markPx - tp.EntryPx) * tp.Contracts * spec.ctVal

		covSz := tp.SlCoveredContracts
		if covSz <= 0 && tp.CurrentSlPx > 0 {
			covSz = tp.Contracts
		}
		if tp.CurrentSlPx > 0 && covSz > 0 {
			qSlPx, _ := quantizePrice(instId, tp.CurrentSlPx)
			seedIds := tp.SlAlgoIds
			if len(seedIds) == 0 && strings.TrimSpace(tp.SlAlgoId) != "" {
				seedIds = splitAlgoIds(tp.SlAlgoId)
			}
			if len(seedIds) == 0 {
				seedIds = []string{a.sim.nextIDLocked("sim_algo")}
			}
			tranches := partitionLotsIntoTranches(covSz, spec.lotSz, len(seedIds))
			for idx, tSz := range tranches {
				aid := ""
				if idx < len(seedIds) && strings.TrimSpace(seedIds[idx]) != "" {
					aid = strings.TrimSpace(seedIds[idx])
				} else {
					aid = a.sim.nextIDLocked("sim_algo")
				}
				a.sim.algos = append(a.sim.algos, &simAlgoOrder{
					AlgoId:          aid,
					InstId:          instId,
					Side:            closeSide,
					OrdType:         "conditional",
					Sz:              tSz,
					SlTriggerPx:     qSlPx,
					SlOrdPx:         "-1",
					SlTriggerPxType: "mark",
					ReduceOnly:      true,
					State:           "live",
					CTimeMs:         openedAt,
					UTimeMs:         nowMs,
				})
			}
		}
	}
	return totalUpl
}

func (a *Adapter) readLatestBarClose(instId string) float64 {
	for _, tf := range []string{"15m", "1H", "4H"} {
		fp := filepath.Join(a.barsDir, fmt.Sprintf("%s_%s.bin", instId, tf))
		f, err := os.Open(fp)
		if err != nil {
			continue
		}
		var hdr [contracts.BarHeaderBytes]byte
		if _, err := io.ReadFull(f, hdr[:]); err != nil {
			_ = f.Close()
			continue
		}
		if string(hdr[0:8]) != contracts.BarMagic {
			_ = f.Close()
			continue
		}
		count := binary.LittleEndian.Uint64(hdr[16:24])
		if count == 0 {
			_ = f.Close()
			continue
		}
		lastOffset := int64(contracts.BarHeaderBytes) + int64(count-1)*int64(contracts.BarRecordBytes)
		var rec [contracts.BarRecordBytes]byte
		if _, err := f.ReadAt(rec[:], lastOffset); err != nil {
			_ = f.Close()
			continue
		}
		_ = f.Close()
		closeBits := binary.LittleEndian.Uint64(rec[32:40])
		closePx := math.Float64frombits(closeBits)
		if !math.IsNaN(closePx) && !math.IsInf(closePx, 0) && closePx > 0 {
			return closePx
		}
	}
	return 0
}

func (a *Adapter) readLiveMarketQuoteFromDisk(instId string) (contracts.LiveQuote, bool) {
	if a.liveMarketPath == "" {
		return contracts.LiveQuote{}, false
	}
	raw, err := os.ReadFile(a.liveMarketPath)
	if err != nil || len(raw) == 0 {
		return contracts.LiveQuote{}, false
	}
	var mkt contracts.LiveMarketFile
	if json.Unmarshal(raw, &mkt) != nil || mkt.Quotes == nil {
		return contracts.LiveQuote{}, false
	}
	q, ok := mkt.Quotes[instId]
	if !ok {
		return contracts.LiveQuote{}, false
	}
	if q.MarkPx <= 0 && q.Bid1 > 0 && q.Ask1 > 0 {
		q.MarkPx = 0.5 * (q.Bid1 + q.Ask1)
	}
	if q.MarkPx <= 0 {
		return contracts.LiveQuote{}, false
	}
	if q.TsMs <= 0 {
		q.TsMs = mkt.UpdatedAtMs
	}
	return q, true
}

func (a *Adapter) simResolveQuoteLocked(instId string, fallbackPx float64) contracts.LiveQuote {
	spec := specFor(instId)
	memQ, hasMem := a.sim.quotes[instId]
	diskQ, hasDisk := a.readLiveMarketQuoteFromDisk(instId)

	// Prefer whichever quote has the newer timestamp if disk live_market.json was updated during a daemon run.
	if hasMem && hasDisk {
		if diskQ.TsMs > memQ.TsMs && diskQ.MarkPx > 0 {
			memQ = diskQ
			a.sim.quotes[instId] = memQ
		}
	} else if !hasMem && hasDisk {
		memQ = diskQ
		hasMem = true
		a.sim.quotes[instId] = memQ
	}

	if hasMem && memQ.MarkPx > 0 {
		if memQ.Bid1 <= 0 || memQ.Ask1 <= 0 {
			hs := math.Max(spec.tickSz*0.5, memQ.MarkPx*0.0001)
			memQ.Bid1 = math.Max(spec.tickSz, memQ.MarkPx-hs)
			memQ.Ask1 = memQ.MarkPx + hs
		}
		if memQ.BidSz1 <= 0 {
			memQ.BidSz1 = 500
		}
		if memQ.AskSz1 <= 0 {
			memQ.AskSz1 = 500
		}
		if memQ.Depth5BidUsd <= 0 {
			memQ.Depth5BidUsd = 450000
		}
		if memQ.Depth5AskUsd <= 0 {
			memQ.Depth5AskUsd = 450000
		}
		if memQ.LastPx <= 0 {
			memQ.LastPx = memQ.MarkPx
		}
		return memQ
	}

	mid := fallbackPx
	if mid <= 0 {
		mid = a.readLatestBarClose(instId)
	}
	if mid <= 0 {
		if fb, ok := simFallbackPrices[instId]; ok {
			mid = fb
		} else {
			mid = 180.0
		}
	}
	hs := math.Max(spec.tickSz*0.5, mid*0.0001)
	q := contracts.LiveQuote{
		InstId:       instId,
		Bid1:         math.Max(spec.tickSz, mid-hs),
		Ask1:         mid + hs,
		BidSz1:       500,
		AskSz1:       500,
		Depth5BidUsd: 450000,
		Depth5AskUsd: 450000,
		MarkPx:       mid,
		LastPx:       mid,
		Open24h:      mid,
		TsMs:         time.Now().UnixMilli(),
	}
	return q
}

func computeSimLiqPx(entryPx float64, isLong bool, lever int) float64 {
	if lever <= 0 {
		lever = 1
	}
	lev := float64(lever)
	if isLong {
		dist := entryPx * (1.0/lev - simDefaultMmr)
		if dist < 0 {
			dist = 0
		}
		return math.Max(0.0000001, entryPx-dist)
	}
	dist := entryPx * (1.0/(lev*(1.0+simDefaultMmr)) - simDefaultMmr/(1.0+simDefaultMmr))
	if dist < 0 {
		dist = entryPx / lev
	}
	return entryPx + dist
}

func partitionLotsIntoTranches(totalQty float64, lotSz float64, desiredTranches int) []float64 {
	if lotSz <= 0 {
		lotSz = 0.01
	}
	totalLots := int(math.Round(totalQty / lotSz))
	if totalLots <= 1 || desiredTranches <= 1 {
		return []float64{math.Round(float64(maxInt(1, totalLots))*lotSz*1e8) / 1e8}
	}
	k := desiredTranches
	if k > totalLots {
		k = totalLots
	}
	if k > 6 {
		k = 6
	}
	if k == 3 && totalLots >= 3 {
		l1 := maxInt(1, (totalLots*40)/100)
		l2 := maxInt(1, (totalLots*35)/100)
		if l1+l2 >= totalLots {
			l1 = 1
			l2 = 1
		}
		l3 := totalLots - l1 - l2
		return []float64{
			math.Round(float64(l1)*lotSz*1e8) / 1e8,
			math.Round(float64(l2)*lotSz*1e8) / 1e8,
			math.Round(float64(l3)*lotSz*1e8) / 1e8,
		}
	}
	out := make([]float64, 0, k)
	base := totalLots / k
	rem := totalLots % k
	for i := 0; i < k; i++ {
		lots := base
		if i < rem {
			lots++
		}
		out = append(out, math.Round(float64(lots)*lotSz*1e8)/1e8)
	}
	return out
}

func maxInt(a, b int) int {
	if a > b {
		return a
	}
	return b
}

func (a *Adapter) openSimPositionLocked(
	instId string,
	isLong bool,
	closeSide string,
	qtyVal float64,
	lever int,
	plan contracts.SizingPlan,
	clOrdId string,
) (*OrderReceipt, error) {
	a.sim.mu.Lock()
	defer a.sim.mu.Unlock()
	a.ensureSimCashInitializedLocked()

	spec := specFor(instId)
	nowMs := time.Now().UnixMilli()
	q := a.simResolveQuoteLocked(instId, plan.LimitPx)

	fillPx := plan.LimitPx
	if isLong && q.Ask1 > 0 && q.Ask1 <= plan.LimitPx {
		fillPx = q.Ask1
	} else if !isLong && q.Bid1 > 0 && q.Bid1 >= plan.LimitPx {
		fillPx = q.Bid1
	}
	fillPx, _ = quantizePrice(instId, fillPx)
	qSlPx, _ := quantizePrice(instId, plan.SlPx)
	var tpVal float64
	if plan.TpPx != nil && *plan.TpPx > 0 {
		tpVal, _ = quantizePrice(instId, *plan.TpPx)
	}

	desiredTranches := a.sim.defaultSplitChildren
	if instN, ok := a.sim.instSplitChildren[instId]; ok && instN > 0 {
		if desiredTranches <= 0 || instN > desiredTranches {
			desiredTranches = instN
		}
	}
	if desiredTranches <= 0 {
		desiredTranches = 1
	}
	tranches := partitionLotsIntoTranches(qtyVal, spec.lotSz, desiredTranches)

	openSide := "buy"
	posDir := "long"
	if !isLong {
		openSide = "sell"
		posDir = "short"
	}

	ordId := a.sim.nextIDLocked("sim_ord")
	algoIds := make([]string, 0, len(tranches))

	// Record multi-child fills & attached multi-child mark-price SL algo orders.
	for _, tSz := range tranches {
		tNotional := tSz * spec.ctVal * fillPx
		entryFee := -(tNotional * simTakerFeePerSide)
		a.sim.cashUsdt += entryFee

		fillRow := map[string]any{
			"instId":   instId,
			"side":     openSide,
			"fillPx":   formatPrice(instId, fillPx),
			"fillSz":   formatQty(instId, tSz),
			"fillPnl":  "0",
			"fee":      fmt.Sprintf("%.6f", entryFee),
			"ordId":    ordId,
			"clOrdId":  clOrdId,
			"tradeId":  a.sim.nextIDLocked("sim_trd"),
			"billId":   a.sim.nextIDLocked("sim_bill"),
			"ts":       strconv.FormatInt(nowMs, 10),
			"fillTime": strconv.FormatInt(nowMs, 10),
		}
		a.sim.fills = append([]map[string]any{fillRow}, a.sim.fills...)

		aid := a.sim.nextIDLocked("sim_algo")
		algoIds = append(algoIds, aid)
		a.sim.algos = append(a.sim.algos, &simAlgoOrder{
			AlgoId:          aid,
			InstId:          instId,
			Side:            closeSide,
			OrdType:         "conditional",
			Sz:              tSz,
			SlTriggerPx:     qSlPx,
			SlOrdPx:         "-1",
			SlTriggerPxType: "mark",
			TpTriggerPx:     tpVal,
			ReduceOnly:      true,
			State:           "live",
			CTimeMs:         nowMs,
			UTimeMs:         nowMs,
		})
	}
	if len(a.sim.fills) > 100 {
		a.sim.fills = a.sim.fills[:100]
	}

	if prev, exists := a.sim.positions[instId]; exists && prev.Side == posDir && prev.Contracts > 0 {
		newTot := prev.Contracts + qtyVal
		wEntry := (prev.EntryPx*prev.Contracts + fillPx*qtyVal) / newTot
		notional := newTot * spec.ctVal * wEntry
		prev.Contracts = math.Round(newTot*1e8) / 1e8
		prev.EntryPx = wEntry
		prev.MarkPx = fillPx
		prev.Leverage = lever
		prev.MarginUsd = notional / float64(lever)
		prev.LiqPx = computeSimLiqPx(wEntry, isLong, lever)
		prev.UpdatedAt = nowMs
	} else {
		notional := qtyVal * spec.ctVal * fillPx
		a.sim.positions[instId] = &simPosition{
			InstId:     instId,
			Side:       posDir,
			Contracts:  qtyVal,
			EntryPx:    fillPx,
			MarkPx:     fillPx,
			Leverage:   lever,
			MarginUsd:  notional / float64(lever),
			LiqPx:      computeSimLiqPx(fillPx, isLong, lever),
			OpenedAtMs: nowMs,
			UpdatedAt:  nowMs,
		}
	}

	// Ensure sim quote cache reflects current market mid so immediate reconciliation sees exact mark.
	if _, hasQ := a.sim.quotes[instId]; !hasQ {
		hs := math.Max(spec.tickSz*0.5, fillPx*0.0001)
		a.sim.quotes[instId] = contracts.LiveQuote{
			InstId:       instId,
			Bid1:         math.Max(spec.tickSz, fillPx-hs),
			Ask1:         fillPx + hs,
			BidSz1:       500,
			AskSz1:       500,
			Depth5BidUsd: 450000,
			Depth5AskUsd: 450000,
			MarkPx:       fillPx,
			LastPx:       fillPx,
			Open24h:      fillPx,
			TsMs:         nowMs,
		}
	}

	a.sim.saveToDiskLocked()

	primaryAlgo := ""
	if len(algoIds) > 0 {
		primaryAlgo = algoIds[0]
	}
	return &OrderReceipt{
		ClOrdId: clOrdId,
		OrdId:   ordId,
		AlgoId:  primaryAlgo,
		AlgoIds: algoIds,
		FillPx:  fillPx,
		FillSz:  qtyVal,
		State:   "filled",
		Raw: map[string]any{
			"mode":    "sim",
			"algoIds": algoIds,
		},
	}, nil
}

func (a *Adapter) closeSimPositionLocked(instId string, closeOrderSide string, clOrdId string) (*OrderReceipt, error) {
	a.sim.mu.Lock()
	defer a.sim.mu.Unlock()
	a.ensureSimCashInitializedLocked()

	pos, ok := a.sim.positions[instId]
	if !ok || pos.Contracts <= 0 {
		return nil, fmt.Errorf("CloseOrReducePosition(%s): no open position in sim exchange", instId)
	}

	spec := specFor(instId)
	nowMs := time.Now().UnixMilli()
	q := a.simResolveQuoteLocked(instId, pos.MarkPx)

	exitPx := q.MarkPx
	if pos.Side == "long" && q.Bid1 > 0 {
		exitPx = q.Bid1
	} else if pos.Side == "short" && q.Ask1 > 0 {
		exitPx = q.Ask1
	}
	if exitPx <= 0 {
		exitPx = pos.EntryPx
	}
	exitPx, _ = quantizePrice(instId, exitPx)

	closedSz := pos.Contracts
	sign := 1.0
	if pos.Side == "short" {
		sign = -1.0
	}
	fillPnl := sign * (exitPx - pos.EntryPx) * closedSz * spec.ctVal
	exitFee := -(exitPx * closedSz * spec.ctVal * simTakerFeePerSide)
	a.sim.cashUsdt += fillPnl + exitFee

	ordId := a.sim.nextIDLocked("sim_close_ord")
	fillRow := map[string]any{
		"instId":   instId,
		"side":     closeOrderSide,
		"fillPx":   formatPrice(instId, exitPx),
		"fillSz":   formatQty(instId, closedSz),
		"fillPnl":  fmt.Sprintf("%.6f", fillPnl),
		"fee":      fmt.Sprintf("%.6f", exitFee),
		"ordId":    ordId,
		"clOrdId":  clOrdId,
		"tradeId":  a.sim.nextIDLocked("sim_trd"),
		"billId":   a.sim.nextIDLocked("sim_bill"),
		"ts":       strconv.FormatInt(nowMs, 10),
		"fillTime": strconv.FormatInt(nowMs, 10),
	}
	a.sim.fills = append([]map[string]any{fillRow}, a.sim.fills...)
	if len(a.sim.fills) > 100 {
		a.sim.fills = a.sim.fills[:100]
	}

	delete(a.sim.positions, instId)
	for _, ao := range a.sim.algos {
		if ao.InstId == instId && ao.State == "live" {
			ao.State = "canceled"
			ao.UTimeMs = nowMs
		}
	}
	a.sim.saveToDiskLocked()

	return &OrderReceipt{
		ClOrdId: clOrdId,
		OrdId:   ordId,
		FillPx:  exitPx,
		FillSz:  closedSz,
		State:   "filled",
		Raw: map[string]any{
			"mode":    "sim",
			"fillPnl": fillPnl,
			"fee":     exitFee,
		},
	}, nil
}

func (a *Adapter) simEvaluateSlTriggersForInstLocked(instId string, markPx float64, tsMs int64) {
	pos, ok := a.sim.positions[instId]
	if !ok || pos.Contracts <= 0 || markPx <= 0 {
		return
	}
	spec := specFor(instId)
	closeSide := "sell"
	sign := 1.0
	if pos.Side == "short" {
		closeSide = "buy"
		sign = -1.0
	}
	if tsMs <= 0 {
		tsMs = time.Now().UnixMilli()
	}

	for _, ao := range a.sim.algos {
		if ao.State != "live" || ao.InstId != instId || ao.Side != closeSide || ao.SlTriggerPx <= 0 {
			continue
		}
		triggered := (pos.Side == "long" && markPx <= ao.SlTriggerPx+1e-9) ||
			(pos.Side == "short" && markPx >= ao.SlTriggerPx-1e-9)
		if !triggered {
			continue
		}

		execSz := ao.Sz
		if ao.CloseFraction >= 0.999 || execSz <= 0 || execSz > pos.Contracts {
			execSz = pos.Contracts
		}
		if execSz <= 1e-12 {
			ao.State = "canceled"
			ao.UTimeMs = tsMs
			continue
		}

		execPx, _ := quantizePrice(instId, markPx)
		fillPnl := sign * (execPx - pos.EntryPx) * execSz * spec.ctVal
		exitFee := -(execPx * execSz * spec.ctVal * simTakerFeePerSide)
		a.sim.cashUsdt += fillPnl + exitFee

		ordId := a.sim.nextIDLocked("sim_sl_ord")
		fillRow := map[string]any{
			"instId":   instId,
			"side":     closeSide,
			"fillPx":   formatPrice(instId, execPx),
			"fillSz":   formatQty(instId, execSz),
			"fillPnl":  fmt.Sprintf("%.6f", fillPnl),
			"fee":      fmt.Sprintf("%.6f", exitFee),
			"ordId":    ordId,
			"algoId":   ao.AlgoId,
			"tradeId":  a.sim.nextIDLocked("sim_trd"),
			"billId":   a.sim.nextIDLocked("sim_bill"),
			"ts":       strconv.FormatInt(tsMs, 10),
			"fillTime": strconv.FormatInt(tsMs, 10),
		}
		a.sim.fills = append([]map[string]any{fillRow}, a.sim.fills...)
		ao.State = "effective"
		ao.UTimeMs = tsMs

		pos.Contracts = math.Round((pos.Contracts-execSz)*1e8) / 1e8
		if pos.Contracts < spec.minSz*0.5 {
			delete(a.sim.positions, instId)
			for _, remAo := range a.sim.algos {
				if remAo.InstId == instId && remAo.State == "live" {
					remAo.State = "canceled"
					remAo.UTimeMs = tsMs
				}
			}
			break
		} else {
			notional := pos.Contracts * spec.ctVal * pos.EntryPx
			pos.MarginUsd = notional / float64(maxInt(1, pos.Leverage))
		}
	}
	if len(a.sim.fills) > 100 {
		a.sim.fills = a.sim.fills[:100]
	}
}

func (a *Adapter) fetchSimAccountBundle() *RawAccountBundle {
	a.sim.mu.Lock()
	defer a.sim.mu.Unlock()
	a.ensureSimCashInitializedLocked()

	nowMs := time.Now().UnixMilli()

	// Refresh post-entry mark prices & evaluate any simulated mark-price SL triggers if live_market.json updated.
	instKeys := make([]string, 0, len(a.sim.positions))
	for k := range a.sim.positions {
		instKeys = append(instKeys, k)
	}
	changed := false
	for _, instId := range instKeys {
		p := a.sim.positions[instId]
		if p == nil || p.Contracts <= 0 {
			continue
		}
		if diskQ, ok := a.readLiveMarketQuoteFromDisk(instId); ok && diskQ.MarkPx > 0 && diskQ.TsMs >= p.OpenedAtMs {
			memQ, hasMem := a.sim.quotes[instId]
			if !hasMem || diskQ.TsMs >= memQ.TsMs {
				a.sim.quotes[instId] = diskQ
				p.MarkPx = diskQ.MarkPx
				prevCount := len(a.sim.fills)
				a.simEvaluateSlTriggersForInstLocked(instId, diskQ.MarkPx, diskQ.TsMs)
				if len(a.sim.fills) != prevCount {
					changed = true
				}
			}
		}
	}
	if changed {
		a.sim.saveToDiskLocked()
	}

	posRows := make([]map[string]any, 0, len(a.sim.positions))
	totalUpl := 0.0
	totalUsedMargin := 0.0

	for _, p := range a.sim.positions {
		if p.Contracts <= 0 {
			continue
		}
		spec := specFor(p.InstId)
		q := a.simResolveQuoteLocked(p.InstId, p.MarkPx)
		markPx := q.MarkPx
		if markPx <= 0 {
			markPx = p.EntryPx
		}
		p.MarkPx = markPx

		sign := 1.0
		signedContracts := p.Contracts
		if p.Side == "short" {
			sign = -1.0
			signedContracts = -p.Contracts
		}
		upl := sign * (markPx - p.EntryPx) * p.Contracts * spec.ctVal
		notional := p.Contracts * spec.ctVal * p.EntryPx
		margin := notional / float64(maxInt(1, p.Leverage))
		p.MarginUsd = margin

		totalUpl += upl
		totalUsedMargin += margin

		posRows = append(posRows, map[string]any{
			"instId":   p.InstId,
			"posSide":  "net",
			"mgnMode":  "isolated",
			"pos":      formatSignedQty(p.InstId, signedContracts),
			"availPos": formatQty(p.InstId, p.Contracts),
			"avgPx":    formatPrice(p.InstId, p.EntryPx),
			"markPx":   formatPrice(p.InstId, markPx),
			"lever":    strconv.Itoa(p.Leverage),
			"margin":   fmt.Sprintf("%.6f", margin),
			"imr":      fmt.Sprintf("%.6f", margin),
			"liqPx":    formatPrice(p.InstId, p.LiqPx),
			"upl":      fmt.Sprintf("%.6f", upl),
			"cTime":    strconv.FormatInt(p.OpenedAtMs, 10),
			"uTime":    strconv.FormatInt(nowMs, 10),
		})
	}

	algoRows := make([]map[string]any, 0, len(a.sim.algos))
	for _, ao := range a.sim.algos {
		if ao.State == "live" {
			algoRows = append(algoRows, simAlgoToMap(ao))
		}
	}

	fillLimit := 20
	if len(a.sim.fills) < fillLimit {
		fillLimit = len(a.sim.fills)
	}
	recentFills := make([]map[string]any, fillLimit)
	for i := 0; i < fillLimit; i++ {
		cp := make(map[string]any, len(a.sim.fills[i]))
		for k, v := range a.sim.fills[i] {
			cp[k] = v
		}
		recentFills[i] = cp
	}

	totalEq := math.Max(0, a.sim.cashUsdt+totalUpl)
	availUsdt := math.Max(0, totalEq-totalUsedMargin)

	balRaw := map[string]any{
		"totalEq": fmt.Sprintf("%.6f", totalEq),
		"details": []any{
			map[string]any{
				"ccy":       "USDT",
				"eq":        fmt.Sprintf("%.6f", totalEq),
				"eqUsd":     fmt.Sprintf("%.6f", totalEq),
				"availEq":   fmt.Sprintf("%.6f", availUsdt),
				"frozenBal": fmt.Sprintf("%.6f", totalUsedMargin),
				"upl":       fmt.Sprintf("%.6f", totalUpl),
			},
		},
	}

	return &RawAccountBundle{
		TotalEqUsd:   totalEq,
		AvailUsdtUsd: availUsdt,
		BalanceRaw:   balRaw,
		Positions:    posRows,
		OpenOrders:   []map[string]any{},
		AlgoOrders:   algoRows,
		RecentFills:  recentFills,
	}
}

func simAlgoToMap(ao *simAlgoOrder) map[string]any {
	m := map[string]any{
		"algoId":          ao.AlgoId,
		"instId":          ao.InstId,
		"side":            ao.Side,
		"ordType":         ao.OrdType,
		"tdMode":          "isolated",
		"sz":              formatQty(ao.InstId, ao.Sz),
		"slTriggerPx":     formatPrice(ao.InstId, ao.SlTriggerPx),
		"slOrdPx":         ao.SlOrdPx,
		"slTriggerPxType": ao.SlTriggerPxType,
		"reduceOnly":      "true",
		"state":           ao.State,
		"cTime":           strconv.FormatInt(ao.CTimeMs, 10),
		"uTime":           strconv.FormatInt(ao.UTimeMs, 10),
	}
	if ao.TpTriggerPx > 0 {
		m["tpTriggerPx"] = formatPrice(ao.InstId, ao.TpTriggerPx)
		m["tpOrdPx"] = "-1"
		m["tpTriggerPxType"] = "mark"
	}
	if ao.CloseFraction > 0 {
		m["closeFraction"] = strconv.FormatFloat(ao.CloseFraction, 'f', -1, 64)
	}
	return m
}

// --- Pure Formatting & Validation Helpers ---

func splitAlgoIds(joined string) []string {
	if strings.TrimSpace(joined) == "" {
		return nil
	}
	parts := strings.Split(joined, ",")
	out := make([]string, 0, len(parts))
	for _, p := range parts {
		p = strings.TrimSpace(p)
		if p != "" {
			out = append(out, p)
		}
	}
	return out
}

func resolveOpenTarget(ctx context.Context, plan contracts.SizingPlan, side string, clOrdId string) (string, string, string) {
	instId := InstIdFromContext(ctx)
	cleanSide := strings.TrimSpace(side)
	cleanClOrd := strings.TrimSpace(clOrdId)

	for _, sep := range []string{":", "|", "/"} {
		if strings.Contains(cleanSide, sep) {
			parts := strings.SplitN(cleanSide, sep, 2)
			if cand := normalizeInstId(parts[0]); isKnownSwap(cand) {
				if instId == "" {
					instId = cand
				}
				cleanSide = parts[1]
				break
			}
			if cand := normalizeInstId(parts[1]); isKnownSwap(cand) {
				if instId == "" {
					instId = cand
				}
				cleanSide = parts[0]
				break
			}
		}
	}

	for _, sep := range []string{":", "|"} {
		if strings.Contains(cleanClOrd, sep) {
			parts := strings.SplitN(cleanClOrd, sep, 2)
			if cand := normalizeInstId(parts[0]); isKnownSwap(cand) {
				if instId == "" {
					instId = cand
				}
				cleanClOrd = parts[1]
				break
			}
		}
	}

	if instId == "" && plan.Allowed && strings.TrimSpace(plan.BlockReason) != "" {
		if cand := normalizeInstId(plan.BlockReason); isKnownSwap(cand) {
			instId = cand
		}
	}
	if instId == "" && cleanClOrd != "" {
		upper := strings.ToUpper(cleanClOrd)
		bestBase := ""
		bestSwap := ""
		for _, sw := range contracts.ActiveSwaps24 {
			base := strings.TrimSuffix(sw, "-USDT-SWAP")
			if strings.Contains(upper, base) && len(base) > len(bestBase) {
				bestBase = base
				bestSwap = sw
			}
		}
		if bestSwap != "" {
			instId = bestSwap
		}
	}

	return instId, cleanSide, cleanClOrd
}

func normalizeInstId(raw string) string {
	s := strings.ToUpper(strings.TrimSpace(raw))
	if s == "" {
		return ""
	}
	if isKnownSwap(s) || strings.HasSuffix(s, "-SWAP") {
		return s
	}
	cand := s + "-USDT-SWAP"
	if isKnownSwap(cand) {
		return cand
	}
	return s
}

func isKnownSwap(instId string) bool {
	_, ok := swapSpecs[instId]
	return ok
}

func normalizeEntrySide(side string) (okxOpenSide string, closeSide string, isLong bool, err error) {
	switch strings.ToLower(strings.TrimSpace(side)) {
	case "long", "buy":
		return "buy", "sell", true, nil
	case "short", "sell":
		return "sell", "buy", false, nil
	default:
		return "", "", false, fmt.Errorf("invalid order/position side %q", side)
	}
}

func closingOrderSide(sideOrPosSide string) (string, error) {
	switch strings.ToLower(strings.TrimSpace(sideOrPosSide)) {
	case "long", "sell":
		return "sell", nil
	case "short", "buy":
		return "buy", nil
	default:
		return "", fmt.Errorf("invalid closing side %q", sideOrPosSide)
	}
}

func ensureValidClOrdId(id string, prefix string) (string, error) {
	id = strings.TrimSpace(id)
	if id == "" {
		var rnd [4]byte
		_, _ = rand.Read(rnd[:])
		id = fmt.Sprintf("%s%d%s", prefix, time.Now().UnixMilli(), hex.EncodeToString(rnd[:]))
		if len(id) > 32 {
			id = id[:32]
		}
		return id, nil
	}
	var b strings.Builder
	for i := 0; i < len(id); i++ {
		c := id[i]
		if (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') {
			b.WriteByte(c)
		}
	}
	clean := b.String()
	if clean == "" {
		return "", fmt.Errorf("BLOCKED [INVALID_CL_ORD_ID]: %q contains no ASCII alphanumeric chars", id)
	}
	if len(clean) > 32 {
		clean = clean[:32]
	}
	return clean, nil
}

func quantizePrice(instId string, px float64) (float64, string) {
	s := formatPrice(instId, px)
	v, _ := strconv.ParseFloat(s, 64)
	return v, s
}

func formatPrice(instId string, px float64) string {
	spec := specFor(instId)
	if spec.tickSz > 0 {
		units := math.Round(px / spec.tickSz)
		px = units * spec.tickSz
	}
	s := strconv.FormatFloat(px, 'f', spec.tickDecs, 64)
	if spec.tickDecs > 0 {
		s = strings.TrimRight(strings.TrimRight(s, "0"), ".")
	}
	return s
}

func formatQty(instId string, sz float64) string {
	_, s := formatContractsFloor(instId, sz)
	return s
}

func formatSignedQty(instId string, signedSz float64) string {
	if signedSz < 0 {
		_, s := formatContractsFloor(instId, -signedSz)
		return "-" + s
	}
	_, s := formatContractsFloor(instId, signedSz)
	return s
}

func formatContractsFloor(instId string, sz float64) (float64, string) {
	spec := specFor(instId)
	if sz <= 0 {
		return 0, "0"
	}
	q := sz
	if spec.lotSz > 0 {
		units := math.Floor((sz / spec.lotSz) + 1e-9)
		q = units * spec.lotSz
	}
	s := strconv.FormatFloat(q, 'f', spec.lotDecs, 64)
	if spec.lotDecs > 0 {
		s = strings.TrimRight(strings.TrimRight(s, "0"), ".")
	}
	if q <= 0 {
		return 0, "0"
	}
	return q, s
}

func firstRowStatus(rows []map[string]any) (string, string) {
	if len(rows) == 0 {
		return "", ""
	}
	return strings.TrimSpace(asString(rows[0]["sCode"])), strings.TrimSpace(asString(rows[0]["sMsg"]))
}

func checkFirstRowSCode(rows []map[string]any, op string) error {
	if len(rows) == 0 {
		return fmt.Errorf("%s: empty response array", op)
	}
	sCode, sMsg := firstRowStatus(rows)
	if sCode != "" && sCode != "0" {
		return fmt.Errorf("%s rejected [%s]: %s", op, sCode, sMsg)
	}
	return nil
}

func isNonFatalTpCode(sCode string) bool {
	return sCode == "51277" || sCode == "51279"
}

func isNonFatalTpErrText(msg string) bool {
	return strings.Contains(msg, "51277") || strings.Contains(msg, "51279")
}

func filterProtectiveSlAlgos(rows []map[string]any, instId string, closeSide string) []map[string]any {
	out := make([]map[string]any, 0, len(rows))
	seen := make(map[string]bool, len(rows))
	for _, r := range rows {
		if asString(r["instId"]) != instId {
			continue
		}
		st := strings.ToLower(strings.TrimSpace(asString(r["state"])))
		if st != "" && st != "live" && st != "partially_effective" {
			continue
		}
		if s := strings.ToLower(strings.TrimSpace(asString(r["side"]))); s != "" && closeSide != "" && s != closeSide {
			continue
		}
		if trigType := strings.ToLower(strings.TrimSpace(asString(r["slTriggerPxType"]))); trigType != "" && trigType != "mark" {
			continue
		}
		if asFloat(r["slTriggerPx"]) <= 0 {
			continue
		}
		aid := strings.TrimSpace(asString(r["algoId"]))
		if aid != "" {
			if seen[aid] {
				continue
			}
			seen[aid] = true
		}
		out = append(out, r)
	}
	return out
}

func asString(v any) string {
	switch t := v.(type) {
	case nil:
		return ""
	case string:
		return t
	case json.Number:
		return t.String()
	case float64:
		return strconv.FormatFloat(t, 'f', -1, 64)
	case bool:
		if t {
			return "true"
		}
		return "false"
	default:
		return fmt.Sprint(t)
	}
}

func asFloat(v any) float64 {
	switch t := v.(type) {
	case nil:
		return 0
	case float64:
		if math.IsNaN(t) || math.IsInf(t, 0) {
			return 0
		}
		return t
	case json.Number:
		f, _ := t.Float64()
		return f
	case string:
		s := strings.TrimSpace(t)
		if s == "" {
			return 0
		}
		f, err := strconv.ParseFloat(s, 64)
		if err != nil || math.IsNaN(f) || math.IsInf(f, 0) {
			return 0
		}
		return f
	case int:
		return float64(t)
	case int64:
		return float64(t)
	default:
		return 0
	}
}

func asInt64(v any) int64 {
	switch t := v.(type) {
	case nil:
		return 0
	case int64:
		return t
	case int:
		return int64(t)
	case float64:
		return int64(t)
	case json.Number:
		n, _ := t.Int64()
		return n
	case string:
		s := strings.TrimSpace(t)
		if s == "" {
			return 0
		}
		if n, err := strconv.ParseInt(s, 10, 64); err == nil {
			return n
		}
		if f, err := strconv.ParseFloat(s, 64); err == nil {
			return int64(f)
		}
		return 0
	default:
		return 0
	}
}
