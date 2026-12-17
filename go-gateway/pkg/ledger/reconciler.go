package ledger

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"aether-v9/pkg/contracts"
	"aether-v9/pkg/okxexec"
)

type instSpec struct {
	CtVal        float64
	LotSz        float64
	MinSz        float64
	TickSz       float64
	IsCryptoBeta bool
}

var instrumentSpecs = map[string]instSpec{
	"BTC-USDT-SWAP":   {CtVal: 0.01, LotSz: 0.01, MinSz: 0.01, TickSz: 0.1, IsCryptoBeta: true},
	"ETH-USDT-SWAP":   {CtVal: 0.1, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: true},
	"SOL-USDT-SWAP":   {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: true},
	"DOGE-USDT-SWAP":  {CtVal: 1000.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.00001, IsCryptoBeta: true},
	"XAU-USDT-SWAP":   {CtVal: 0.001, LotSz: 1.0, MinSz: 1.0, TickSz: 0.1, IsCryptoBeta: false},
	"XAG-USDT-SWAP":   {CtVal: 0.01, LotSz: 1.0, MinSz: 1.0, TickSz: 0.01, IsCryptoBeta: false},
	"QQQ-USDT-SWAP":   {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"SPY-USDT-SWAP":   {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"NVDA-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"MU-USDT-SWAP":    {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"MSTR-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: true},
	"INTC-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.1, MinSz: 0.1, TickSz: 0.01, IsCryptoBeta: false},
	"AMD-USDT-SWAP":   {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"GOOGL-USDT-SWAP": {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"TSLA-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"MRVL-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"AAPL-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"TSM-USDT-SWAP":   {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"ORCL-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"AVGO-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"META-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"AMZN-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"MSFT-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: false},
	"COIN-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, IsCryptoBeta: true},
}

func getInstSpec(instId string) instSpec {
	if s, ok := instrumentSpecs[instId]; ok {
		return s
	}
	return instSpec{CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01}
}

// ClosedTradeRecord is appended to state/v9/trades.jsonl whenever an open position closes.
type ClosedTradeRecord struct {
	ClosedAtMs        int64    `json:"closedAtMs"`
	ClosedAtIso       string   `json:"closedAtIso"`
	OpenedAtMs        int64    `json:"openedAtMs"`
	InstId            string   `json:"instId"`
	Side              string   `json:"side"`
	Profile           string   `json:"profile"`
	Contracts         float64  `json:"contracts"`
	Leverage          int      `json:"leverage"`
	MarginUsd         float64  `json:"marginUsd"`
	EntryRiskPct      float64  `json:"entryRiskPct"`
	StopDistPct       float64  `json:"stopDistPct"`
	EntryPx           float64  `json:"entryPx"`
	ExitPx            float64  `json:"exitPx"`
	BestPx            float64  `json:"bestPx"`
	WorstPx           float64  `json:"worstPx"`
	FinalSlPx         float64  `json:"finalSlPx"`
	InitialRiskDistPx float64  `json:"initialRiskDistPx"`
	InitialRiskUsd    float64  `json:"initialRiskUsd"`
	FillPnl           float64  `json:"fillPnl"`
	Fees              float64  `json:"fees"`
	NetPnl            float64  `json:"netPnl"`
	RealizedR         float64  `json:"realizedR"`
	MfeR              float64  `json:"mfeR"`
	GenomeId          string   `json:"genomeId"`
	Generation        uint64   `json:"generation"`
	SetupFamily       string   `json:"setupFamily,omitempty"`
	IsAPlus           bool     `json:"isAPlus,omitempty"`
	SlAlgoIds         []string `json:"slAlgoIds,omitempty"`
	EntryOrdId        string   `json:"entryOrdId,omitempty"`
	EntryClOrdId      string   `json:"entryClOrdId,omitempty"`
	ExitOrdId         string   `json:"exitOrdId,omitempty"`
	EntryReason       string   `json:"entryReason"`
	ExitReason        string   `json:"exitReason"`
	IsStopLoss        bool     `json:"isStopLoss"`
}

// OrderIntentRecord tracks pre-submit / filled / closed lifecycle in state/order_intents.json.
type OrderIntentRecord struct {
	ClOrdId         string   `json:"clOrdId"`
	InstId          string   `json:"instId"`
	Sleeve          string   `json:"sleeve"`
	Side            string   `json:"side"`    // "buy" | "sell"
	PosSide         string   `json:"posSide"` // "long" | "short"
	OrdType         string   `json:"ordType"`
	IntentClass     string   `json:"intentClass"` // "RISK_INCREASING" | "RISK_REDUCING"
	Action          string   `json:"action"`      // "OPEN_PERP" | "CLOSE_PERP" | "MOVE_SL"
	ReduceOnly      bool     `json:"reduceOnly"`
	Status          string   `json:"status"` // "SUBMITTED" | "FILLED" | "CLOSED" | "FAILED"
	TargetContracts float64  `json:"targetContracts"`
	FilledContracts float64  `json:"filledContracts"`
	FilledVwap      float64  `json:"filledVwap,omitempty"`
	ExitPx          float64  `json:"exitPx,omitempty"`
	FeesUsdSigned   float64  `json:"feesUsdSigned"`
	RealizedNetPnl  float64  `json:"realizedNetPnl,omitempty"`
	RealizedR       float64  `json:"realizedR,omitempty"`
	LimitTick       float64  `json:"limitTick"`
	StopTick        float64  `json:"stopTick"`
	StopDistPx      float64  `json:"stopDistPx"`
	StopDistPct     float64  `json:"stopDistPct"`
	RiskPct         float64  `json:"riskPct"`
	Leverage        int      `json:"leverage"`
	MarginUsd       float64  `json:"marginUsd"`
	MaxRiskUsd      float64  `json:"maxRiskUsd"`
	GenomeId        string   `json:"genomeId"`
	Generation      uint64   `json:"generation"`
	EntryReason     string   `json:"entryReason,omitempty"`
	ExitReason      string   `json:"exitReason,omitempty"`
	ExchangeOrdId   string   `json:"exchangeOrdId,omitempty"`
	ExitOrdId       string   `json:"exitOrdId,omitempty"`
	AlgoId          string   `json:"algoId,omitempty"`
	SlAlgoIds       []string `json:"slAlgoIds,omitempty"`
	CreatedAtMs     int64    `json:"createdAtMs"`
	UpdatedAtMs     int64    `json:"updatedAtMs"`
	ReconciledAtMs  int64    `json:"reconciledAtMs,omitempty"`
	LastError       string   `json:"lastError,omitempty"`
}

// ledgerMeta persists original entry contract counts, entry fees, TWR high-water marks, and V10 circuit-breaker latches across restarts.
type ledgerMeta struct {
	Units               float64            `json:"units"`
	PeakUnitNav         float64            `json:"peakUnitNav"`
	LastTotalEqUsd      float64            `json:"lastTotalEqUsd"`
	LastAvailUsdtUsd    float64            `json:"lastAvailUsdtUsd"`
	UsedMarginUsd       float64            `json:"usedMarginUsd"`
	Dd20FlattenPaused   bool               `json:"dd20FlattenPaused"`
	Dd20LatchedAtMs     int64              `json:"dd20LatchedAtMs,omitempty"`
	Dd20ClearedAtMs     int64              `json:"dd20ClearedAtMs,omitempty"`
	SlStreakPaused      bool               `json:"slStreakPaused"`
	SlStreakLatchedAtMs int64              `json:"slStreakLatchedAtMs,omitempty"`
	SlStreakClearedAtMs int64              `json:"slStreakClearedAtMs,omitempty"`
	InitialContracts    map[string]float64 `json:"initialContracts"`
	EntryFeeByInst      map[string]float64 `json:"entryFeeByInst"`
	EntryOrdIdByInst    map[string]string  `json:"entryOrdIdByInst"`
	EntryClOrdByInst    map[string]string  `json:"entryClOrdByInst"`
	ExitReasonByInst    map[string]string  `json:"exitReasonByInst,omitempty"`
	ExitOrdIdByInst     map[string]string  `json:"exitOrdIdByInst,omitempty"`
}

type Manager struct {
	mu              sync.Mutex
	rootDir         string
	cfg             *contracts.V9Config
	wakeSeq         int64
	wakeSeqLoaded   bool
	lastEqHistoryMs   int64
	recentClosedQueue []ClosedTradeRecord
}

// DrainNewlyClosedTrades atomically pops all ClosedTradeRecords reconciled since the previous drain.
func (m *Manager) DrainNewlyClosedTrades() []ClosedTradeRecord {
	m.mu.Lock()
	defer m.mu.Unlock()
	if len(m.recentClosedQueue) == 0 {
		return nil
	}
	out := make([]ClosedTradeRecord, len(m.recentClosedQueue))
	copy(out, m.recentClosedQueue)
	m.recentClosedQueue = nil
	return out
}

func NewManager(rootDir string, cfg *contracts.V9Config) *Manager {
	if rootDir == "" {
		if wd, err := os.Getwd(); err == nil {
			rootDir = wd
		} else {
			rootDir = "."
		}
	}
	return &Manager{
		rootDir: rootDir,
		cfg:     cfg,
	}
}

func (m *Manager) resolvePath(rel, fallback string) string {
	p := strings.TrimSpace(rel)
	if p == "" {
		p = fallback
	}
	if filepath.IsAbs(p) {
		return p
	}
	return filepath.Join(m.rootDir, p)
}

func (m *Manager) positionsPath() string {
	rel := ""
	if m.cfg != nil {
		rel = m.cfg.Paths.PositionsPath
	}
	return m.resolvePath(rel, "state/v9/positions.json")
}

func (m *Manager) tradesJsonlPath() string {
	rel := ""
	if m.cfg != nil {
		rel = m.cfg.Paths.TradesJsonlPath
	}
	return m.resolvePath(rel, "state/v9/trades.jsonl")
}

func (m *Manager) journalPath() string {
	rel := ""
	if m.cfg != nil {
		rel = m.cfg.Paths.JournalPath
	}
	return m.resolvePath(rel, "journal/trades.md")
}

func (m *Manager) wakeQueuePath() string {
	rel := ""
	if m.cfg != nil {
		rel = m.cfg.Paths.WakeQueuePath
	}
	return m.resolvePath(rel, "state/v9/wake_events.jsonl")
}

func (m *Manager) activeGenomePath() string {
	rel := ""
	if m.cfg != nil {
		rel = m.cfg.Paths.ActiveGenomePath
	}
	return m.resolvePath(rel, "state/v9/active_genome.json")
}

func (m *Manager) orderIntentsPath() string {
	rel := ""
	if m.cfg != nil {
		rel = m.cfg.Paths.OrderIntentsPath
	}
	if strings.TrimSpace(rel) != "" {
		return m.resolvePath(rel, "state/order_intents.json")
	}
	return filepath.Join(m.legacyStateDir(), "order_intents.json")
}

func (m *Manager) stateDir() string {
	rel := ""
	if m.cfg != nil {
		rel = m.cfg.Paths.StateDir
	}
	return m.resolvePath(rel, "state/v9")
}

func (m *Manager) legacyStateDir() string {
	rel := ""
	if m.cfg != nil {
		rel = m.cfg.Paths.LegacyStateDir
	}
	return m.resolvePath(rel, "state")
}

func (m *Manager) memoryDir() string {
	rel := ""
	if m.cfg != nil {
		rel = m.cfg.Paths.MemoryDir
	}
	return m.resolvePath(rel, "memory")
}

func (m *Manager) metaPath() string {
	return filepath.Join(m.stateDir(), "ledger_meta.json")
}

func (m *Manager) defaultProfile() string {
	if m.cfg != nil && strings.TrimSpace(m.cfg.Trading.DefaultExitProfile) != "" {
		return strings.ToUpper(strings.TrimSpace(m.cfg.Trading.DefaultExitProfile))
	}
	return "RUNNER_PURE"
}

func (m *Manager) accountUID() string {
	if m.cfg != nil && strings.TrimSpace(m.cfg.Account.UID) != "" {
		return strings.TrimSpace(m.cfg.Account.UID)
	}
	return ""
}

func (m *Manager) cfgVersion() string {
	if m.cfg != nil && strings.TrimSpace(m.cfg.Version) != "" {
		return strings.TrimSpace(m.cfg.Version)
	}
	return "10.0.0"
}

// readActiveGenomeVersionLocked resolves the currently active parameter version (genomeId & generation) from state/v9/active_genome.json.
func (m *Manager) readActiveGenomeVersionLocked() (string, uint64) {
	raw, err := os.ReadFile(m.activeGenomePath())
	if err == nil && len(bytes.TrimSpace(raw)) > 0 {
		var doc map[string]any
		if json.Unmarshal(raw, &doc) == nil {
			gid := strings.TrimSpace(asString(doc["genomeId"]))
			if gid == "" {
				gid = strings.TrimSpace(asString(doc["genome_id"]))
			}
			gen := uint64(0)
			if g := asInt64(doc["generation"]); g > 0 {
				gen = uint64(g)
			}
			if gid != "" {
				if gen == 0 {
					gen = 1
				}
				return gid, gen
			}
		}
	}
	return "v10.0_MultiHorizon_Runner", 1
}

// ReadActiveGenomeVersion returns the currently active genomeId and generation.
func (m *Manager) ReadActiveGenomeVersion() (string, uint64) {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.readActiveGenomeVersionLocked()
}

// writeJsonAtomic writes JSON atomically via temp file + fsync + rename (P17 Fix).
func writeJsonAtomic(path string, data any) error {
	raw, err := json.MarshalIndent(data, "", "  ")
	if err != nil {
		return fmt.Errorf("marshal json for %s: %w", path, err)
	}
	raw = append(raw, '\n')
	return writeBytesAtomic(path, raw)
}

func writeJsonCompactAtomic(path string, data any) error {
	raw, err := json.Marshal(data)
	if err != nil {
		return fmt.Errorf("marshal compact json for %s: %w", path, err)
	}
	raw = append(raw, '\n')
	return writeBytesAtomic(path, raw)
}

func writeBytesAtomic(path string, raw []byte) error {
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return fmt.Errorf("mkdir %s: %w", dir, err)
	}
	tmp, err := os.CreateTemp(dir, "."+filepath.Base(path)+".*.tmp")
	if err != nil {
		return fmt.Errorf("create temp in %s: %w", dir, err)
	}
	tmpName := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpName)
		}
	}()

	_ = tmp.Chmod(0o644)
	if _, err := tmp.Write(raw); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("write temp %s: %w", tmpName, err)
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("fsync temp %s: %w", tmpName, err)
	}
	if err := tmp.Close(); err != nil {
		return fmt.Errorf("close temp %s: %w", tmpName, err)
	}
	if err := os.Rename(tmpName, path); err != nil {
		return fmt.Errorf("rename %s -> %s: %w", tmpName, path, err)
	}
	cleanup = false
	if d, err := os.Open(dir); err == nil {
		_ = d.Sync()
		_ = d.Close()
	}
	return nil
}

func appendJsonlLine(path string, record any) error {
	raw, err := json.Marshal(record)
	if err != nil {
		return fmt.Errorf("marshal jsonl for %s: %w", path, err)
	}
	raw = append(raw, '\n')
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return fmt.Errorf("mkdir for %s: %w", path, err)
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return fmt.Errorf("open %s: %w", path, err)
	}
	defer f.Close()
	if _, err := f.Write(raw); err != nil {
		return fmt.Errorf("append %s: %w", path, err)
	}
	return f.Sync()
}

func appendTextFile(path string, text string) error {
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return fmt.Errorf("mkdir for %s: %w", path, err)
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return fmt.Errorf("open %s: %w", path, err)
	}
	defer f.Close()
	if _, err := f.WriteString(text); err != nil {
		return fmt.Errorf("append %s: %w", path, err)
	}
	return f.Sync()
}

func normalizeSlAlgoIds(primary string, ids []string) (string, []string) {
	seen := map[string]bool{}
	var out []string
	add := func(raw string) {
		for _, tok := range strings.Split(raw, ",") {
			s := strings.TrimSpace(tok)
			if s != "" && !seen[s] {
				seen[s] = true
				out = append(out, s)
			}
		}
	}
	for _, id := range ids {
		add(id)
	}
	add(primary)
	if len(out) == 0 {
		return "", nil
	}
	p := strings.TrimSpace(primary)
	if p == "" || strings.Contains(p, ",") {
		p = out[0]
	}
	return p, out
}

// loadOrderIntentsDocLocked reads state/order_intents.json preserving any existing historical intents.
func (m *Manager) loadOrderIntentsDocLocked(nowIso string) map[string]any {
	doc := map[string]any{
		"schemaVersion": "v7.0",
		"updatedAt":     nowIso,
		"intents":       map[string]any{},
	}
	raw, err := os.ReadFile(m.orderIntentsPath())
	if err == nil && len(bytes.TrimSpace(raw)) > 0 {
		_ = json.Unmarshal(raw, &doc)
	}
	if doc["schemaVersion"] == nil {
		doc["schemaVersion"] = "v7.0"
	}
	if _, ok := doc["intents"].(map[string]any); !ok {
		doc["intents"] = map[string]any{}
	}
	return doc
}

func (m *Manager) upsertOrderIntentLocked(rec OrderIntentRecord, nowMs int64, nowIso string) error {
	if strings.TrimSpace(rec.ClOrdId) == "" {
		return nil
	}
	doc := m.loadOrderIntentsDocLocked(nowIso)
	intents, _ := doc["intents"].(map[string]any)
	if rec.Sleeve == "" {
		rec.Sleeve = "PERP"
	}
	if rec.CreatedAtMs <= 0 {
		if prev, ok := intents[rec.ClOrdId].(map[string]any); ok {
			if c := asInt64(prev["createdAtMs"]); c > 0 {
				rec.CreatedAtMs = c
			}
		}
		if rec.CreatedAtMs <= 0 {
			rec.CreatedAtMs = nowMs
		}
	}
	if rec.UpdatedAtMs <= 0 {
		rec.UpdatedAtMs = nowMs
	}
	rawRec, err := json.Marshal(rec)
	if err != nil {
		return err
	}
	var asMap map[string]any
	if err := json.Unmarshal(rawRec, &asMap); err != nil {
		return err
	}
	if prev, ok := intents[rec.ClOrdId].(map[string]any); ok {
		for k, v := range prev {
			if _, exists := asMap[k]; !exists {
				asMap[k] = v
			}
		}
	}
	intents[rec.ClOrdId] = asMap
	doc["updatedAt"] = nowIso
	doc["intents"] = intents
	return writeJsonAtomic(m.orderIntentsPath(), doc)
}

// RecordOrderIntent persists an order intent to state/order_intents.json prior to or right after venue execution.
func (m *Manager) RecordOrderIntent(rec OrderIntentRecord) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	nowMs := time.Now().UTC().UnixMilli()
	nowIso := time.UnixMilli(nowMs).UTC().Format("2006-01-02T15:04:05.000Z")
	return m.upsertOrderIntentLocked(rec, nowMs, nowIso)
}

// LoadPositions reads tracked positions from state/v9/positions.json safely.
func (m *Manager) LoadPositions() ([]contracts.TrackedPosition, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.loadPositionsLocked()
}

func (m *Manager) loadPositionsLocked() ([]contracts.TrackedPosition, error) {
	p := m.positionsPath()
	raw, err := os.ReadFile(p)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return []contracts.TrackedPosition{}, nil
		}
		return []contracts.TrackedPosition{}, err
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 {
		return []contracts.TrackedPosition{}, nil
	}
	var list []contracts.TrackedPosition
	if trimmed[0] == '[' {
		if err := json.Unmarshal(trimmed, &list); err != nil {
			return []contracts.TrackedPosition{}, err
		}
	} else {
		var wrapper struct {
			Positions []contracts.TrackedPosition `json:"positions"`
		}
		if err := json.Unmarshal(trimmed, &wrapper); err != nil {
			return []contracts.TrackedPosition{}, err
		}
		list = wrapper.Positions
	}
	if list == nil {
		list = []contracts.TrackedPosition{}
	}
	for i := range list {
		list[i].SlAlgoId, list[i].SlAlgoIds = normalizeSlAlgoIds(list[i].SlAlgoId, list[i].SlAlgoIds)
	}
	return list, nil
}

func (m *Manager) savePositionsLocked(positions []contracts.TrackedPosition) error {
	if positions == nil {
		positions = []contracts.TrackedPosition{}
	}
	for i := range positions {
		positions[i].SlAlgoId, positions[i].SlAlgoIds = normalizeSlAlgoIds(positions[i].SlAlgoId, positions[i].SlAlgoIds)
	}
	return writeJsonAtomic(m.positionsPath(), positions)
}

func (m *Manager) loadMetaLocked() ledgerMeta {
	meta := ledgerMeta{
		InitialContracts: map[string]float64{},
		EntryFeeByInst:   map[string]float64{},
		EntryOrdIdByInst: map[string]string{},
		EntryClOrdByInst: map[string]string{},
		ExitReasonByInst: map[string]string{},
		ExitOrdIdByInst:  map[string]string{},
	}
	raw, err := os.ReadFile(m.metaPath())
	if err == nil && len(bytes.TrimSpace(raw)) > 0 {
		_ = json.Unmarshal(raw, &meta)
	}
	if meta.InitialContracts == nil {
		meta.InitialContracts = map[string]float64{}
	}
	if meta.EntryFeeByInst == nil {
		meta.EntryFeeByInst = map[string]float64{}
	}
	if meta.EntryOrdIdByInst == nil {
		meta.EntryOrdIdByInst = map[string]string{}
	}
	if meta.EntryClOrdByInst == nil {
		meta.EntryClOrdByInst = map[string]string{}
	}
	if meta.ExitReasonByInst == nil {
		meta.ExitReasonByInst = map[string]string{}
	}
	if meta.ExitOrdIdByInst == nil {
		meta.ExitOrdIdByInst = map[string]string{}
	}
	return meta
}

func (m *Manager) saveMetaLocked(meta ledgerMeta) error {
	return writeJsonAtomic(m.metaPath(), meta)
}

func sumPositionsMarginUsd(positions []contracts.TrackedPosition) float64 {
	total := 0.0
	for _, p := range positions {
		if p.Contracts <= 0 {
			continue
		}
		mgn := p.MarginUsd
		if mgn <= 0 && p.EntryPx > 0 {
			spec := getInstSpec(p.InstId)
			lev := p.Leverage
			if lev <= 0 {
				lev = 5
			}
			mgn = (p.Contracts * spec.CtVal * p.EntryPx) / float64(lev)
		}
		if mgn > 0 && !math.IsNaN(mgn) && !math.IsInf(mgn, 0) {
			total += mgn
		}
	}
	return total
}

// LoadAccountState returns a best-effort AccountState bootstrapped from local disk files before an online sync.
func (m *Manager) LoadAccountState() contracts.AccountState {
	m.mu.Lock()
	defer m.mu.Unlock()
	meta := m.loadMetaLocked()
	positions, _ := m.loadPositionsLocked()
	usedMgn := sumPositionsMarginUsd(positions)
	if usedMgn <= 0 && meta.UsedMarginUsd > 0 && len(positions) > 0 {
		usedMgn = meta.UsedMarginUsd
	}
	acct := m.computeNavAndSentinelLocked(&meta, meta.LastTotalEqUsd, meta.LastAvailUsdtUsd, usedMgn, time.Now().UTC().UnixMilli())
	acct.InFlightOpenSymbols = []string{}
	return acct
}

// RefreshSentinelFlags performs a fast (<5us) filesystem check for KILL_SWITCH and PAUSE_ENTRIES.
func (m *Manager) RefreshSentinelFlags(acct *contracts.AccountState) {
	if acct == nil {
		return
	}
	legacyDir := m.legacyStateDir()
	v9StateDir := m.stateDir()
	acct.KillSwitch = fileExistsNonDir(filepath.Join(legacyDir, "KILL_SWITCH")) ||
		fileExistsNonDir(filepath.Join(v9StateDir, "KILL_SWITCH"))
	if fileExistsNonDir(filepath.Join(legacyDir, "PAUSE_ENTRIES")) ||
		fileExistsNonDir(filepath.Join(v9StateDir, "PAUSE_ENTRIES")) {
		acct.PauseEntries = true
	}
}

func fileExistsNonDir(path string) bool {
	st, err := os.Stat(path)
	return err == nil && !st.IsDir()
}

type navLedgerDisk struct {
	Units           float64 `json:"units"`
	UnitNav         float64 `json:"unitNav"`
	PeakUnitNav     float64 `json:"peakUnitNav"`
	DdPct           float64 `json:"ddPct"`
	LastTotalEqUsd  float64 `json:"lastTotalEqUsd"`
	DrawdownControl struct {
		HaltActive bool `json:"haltActive"`
	} `json:"drawdownControl"`
}

func (m *Manager) readNavLedgerLocked() (navLedgerDisk, bool) {
	var nl navLedgerDisk
	navPath := filepath.Join(m.legacyStateDir(), "nav_ledger.json")
	raw, err := os.ReadFile(navPath)
	if err != nil {
		return nl, false
	}
	if err := json.Unmarshal(raw, &nl); err != nil {
		return nl, false
	}
	return nl, true
}

func isStopLossTradeRecord(rec ClosedTradeRecord) bool {
	if rec.IsStopLoss {
		return true
	}
	if rec.NetPnl >= 0 {
		return false
	}
	reasonUp := strings.ToUpper(strings.TrimSpace(rec.ExitReason))
	if strings.Contains(reasonUp, "STOP_LOSS") || strings.Contains(reasonUp, "SL_HIT") || strings.Contains(reasonUp, "HARD_SL") {
		return true
	}
	if strings.HasPrefix(reasonUp, "ADMIT_WRONG") || strings.Contains(reasonUp, "DD_20PCT") || strings.Contains(reasonUp, "MANUAL") {
		return false
	}
	// Legacy or direct exchange SL hit where ExitReason was empty and position had a FinalSlPx.
	if reasonUp == "" && rec.FinalSlPx > 0 {
		return true
	}
	return false
}

// compute36hLossAndSlStreakLocked returns (recentLosses36h, consecutiveSl36h) from state/v9/trades.jsonl.
// Section 2.3: consecutiveSl36h counts consecutive stop-loss trades within the trailing 36h window
// (reset by any winning or non-SL proactive exit, or by an operator --confirm-sl-review timestamp).
func (m *Manager) compute36hLossAndSlStreakLocked(nowMs int64, clearedAtMs int64) (int, int) {
	cutoffMs := nowMs - 36*3600*1000
	streakCutoff := cutoffMs
	if clearedAtMs > streakCutoff {
		streakCutoff = clearedAtMs
	}

	raw, err := os.ReadFile(m.tradesJsonlPath())
	if err != nil || len(raw) == 0 {
		return 0, 0
	}

	var recs []ClosedTradeRecord
	sc := bufio.NewScanner(bytes.NewReader(raw))
	sc.Buffer(make([]byte, 64*1024), 1024*1024)
	for sc.Scan() {
		line := bytes.TrimSpace(sc.Bytes())
		if len(line) == 0 {
			continue
		}
		var rec ClosedTradeRecord
		if json.Unmarshal(line, &rec) == nil {
			recs = append(recs, rec)
		}
	}
	sort.SliceStable(recs, func(i, j int) bool { return recs[i].ClosedAtMs < recs[j].ClosedAtMs })

	losses := 0
	consecSl := 0
	for _, rec := range recs {
		if rec.ClosedAtMs >= cutoffMs && rec.NetPnl < 0 {
			losses++
		}
		if rec.ClosedAtMs > streakCutoff {
			if isStopLossTradeRecord(rec) {
				consecSl++
			} else {
				consecSl = 0
			}
		}
	}
	return losses, consecSl
}

func (m *Manager) computeNavAndSentinelLocked(
	meta *ledgerMeta,
	totalEqUsd float64,
	availUsdtUsd float64,
	usedMarginUsd float64,
	nowMs int64,
) contracts.AccountState {
	nl, hasNl := m.readNavLedgerLocked()

	if totalEqUsd <= 0 {
		if meta.LastTotalEqUsd > 0 {
			totalEqUsd = meta.LastTotalEqUsd
		} else if hasNl && nl.LastTotalEqUsd > 0 {
			totalEqUsd = nl.LastTotalEqUsd
		}
	}
	if availUsdtUsd <= 0 && meta.LastAvailUsdtUsd > 0 && totalEqUsd == meta.LastTotalEqUsd {
		availUsdtUsd = meta.LastAvailUsdtUsd
	}

	units := 0.0
	if meta.Units > 0 {
		units = meta.Units
	} else if hasNl && nl.Units > 0 {
		units = nl.Units
	} else if totalEqUsd > 0 {
		units = totalEqUsd
	}

	unitNav := 1.0
	if totalEqUsd > 0 && units > 0 {
		unitNav = totalEqUsd / units
	} else if hasNl && nl.UnitNav > 0 {
		unitNav = nl.UnitNav
	}

	peakUnitNav := unitNav
	if meta.Dd20ClearedAtMs == 0 && hasNl && nl.PeakUnitNav > peakUnitNav {
		peakUnitNav = nl.PeakUnitNav
	}
	if meta.PeakUnitNav > peakUnitNav {
		peakUnitNav = meta.PeakUnitNav
	}
	if peakUnitNav <= 0 {
		peakUnitNav = 1.0
	}

	twrDdPct := 0.0
	if peakUnitNav > 0 && unitNav < peakUnitNav {
		twrDdPct = ((peakUnitNav - unitNav) / peakUnitNav) * 100.0
		if twrDdPct < 0 {
			twrDdPct = 0
		}
	}

	if units > 0 {
		meta.Units = units
	}
	if peakUnitNav > meta.PeakUnitNav {
		meta.PeakUnitNav = peakUnitNav
	}
	if totalEqUsd > 0 {
		meta.LastTotalEqUsd = totalEqUsd
	}
	if availUsdtUsd >= 0 {
		meta.LastAvailUsdtUsd = availUsdtUsd
	}
	if usedMarginUsd >= 0 {
		meta.UsedMarginUsd = usedMarginUsd
	}

	recentLosses36h, consecSl36h := m.compute36hLossAndSlStreakLocked(nowMs, meta.SlStreakClearedAtMs)

	// Latch Section 2.3 circuit breakers persistently across restarts until explicit operator confirmation.
	metaDirty := false
	if twrDdPct >= contracts.MaxDrawdownHaltPct-1e-9 && !meta.Dd20FlattenPaused {
		meta.Dd20FlattenPaused = true
		meta.Dd20LatchedAtMs = nowMs
		metaDirty = true
	}
	if consecSl36h >= 2 && !meta.SlStreakPaused {
		meta.SlStreakPaused = true
		meta.SlStreakLatchedAtMs = nowMs
		metaDirty = true
	}
	if metaDirty {
		_ = m.saveMetaLocked(*meta)
	}

	legacyDir := m.legacyStateDir()
	v9StateDir := m.stateDir()
	killSwitch := fileExistsNonDir(filepath.Join(legacyDir, "KILL_SWITCH")) ||
		fileExistsNonDir(filepath.Join(v9StateDir, "KILL_SWITCH"))
	pauseEntries := fileExistsNonDir(filepath.Join(legacyDir, "PAUSE_ENTRIES")) ||
		fileExistsNonDir(filepath.Join(v9StateDir, "PAUSE_ENTRIES")) ||
		(hasNl && nl.DrawdownControl.HaltActive) ||
		meta.Dd20FlattenPaused ||
		meta.SlStreakPaused

	return contracts.AccountState{
		TotalEqUsd:          totalEqUsd,
		AvailUsdtUsd:        availUsdtUsd,
		UsedMarginUsd:       meta.UsedMarginUsd,
		UnitNav:             unitNav,
		PeakUnitNav:         peakUnitNav,
		TwrDdPct:            twrDdPct,
		KillSwitch:          killSwitch,
		PauseEntries:        pauseEntries,
		RecentLosses36h:     recentLosses36h,
		ConsecutiveSl36h:    consecSl36h,
		Dd20FlattenPaused:   meta.Dd20FlattenPaused,
		SlStreakPaused:      meta.SlStreakPaused,
		InFlightOpenSymbols: []string{},
	}
}

// LatchDd20FlattenPaused explicitly latches dd20FlattenPaused = true in persistent ledger_meta.json.
func (m *Manager) LatchDd20FlattenPaused(reason string) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	nowMs := time.Now().UTC().UnixMilli()
	nowIso := time.UnixMilli(nowMs).UTC().Format("2006-01-02T15:04:05.000Z")
	meta := m.loadMetaLocked()
	if !meta.Dd20FlattenPaused {
		meta.Dd20FlattenPaused = true
		meta.Dd20LatchedAtMs = nowMs
		if err := m.saveMetaLocked(meta); err != nil {
			return err
		}
		note := strings.TrimSpace(reason)
		if note == "" {
			note = "TWR drawdown >= 20.0% redline"
		}
		_ = appendTextFile(m.journalPath(), fmt.Sprintf("\n- [%s] **CIRCUIT BREAKER LATCHED** `DD_20PCT_FLATTEN_AND_PAUSE` (%s). Manual `./bin/v9 resume --confirm-dd-reset` required.\n", nowIso, note))
	}
	return nil
}

// ConfirmDdReset clears the 20% drawdown flatten-and-pause latch upon explicit operator confirmation
// (`./bin/v9 resume --confirm-dd-reset`) and rebases PeakUnitNav to current UnitNav so post-confirmation trading can resume.
func (m *Manager) ConfirmDdReset() (contracts.AccountState, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	nowMs := time.Now().UTC().UnixMilli()
	nowIso := time.UnixMilli(nowMs).UTC().Format("2006-01-02T15:04:05.000Z")
	meta := m.loadMetaLocked()
	positions, _ := m.loadPositionsLocked()
	usedMgn := sumPositionsMarginUsd(positions)

	unitNav := 1.0
	if meta.LastTotalEqUsd > 0 && meta.Units > 0 {
		unitNav = meta.LastTotalEqUsd / meta.Units
	}
	meta.Dd20FlattenPaused = false
	meta.Dd20ClearedAtMs = nowMs
	meta.PeakUnitNav = unitNav
	if err := m.saveMetaLocked(meta); err != nil {
		return contracts.AccountState{}, err
	}
	_ = appendTextFile(m.journalPath(), fmt.Sprintf("\n- [%s] **OPERATOR RESUME** `--confirm-dd-reset` confirmed; `dd20FlattenPaused` cleared and peakUnitNav rebased to `%.6f`.\n", nowIso, unitNav))
	acct := m.computeNavAndSentinelLocked(&meta, meta.LastTotalEqUsd, meta.LastAvailUsdtUsd, usedMgn, nowMs)
	return acct, nil
}

// ConfirmSlStreakReview clears the 36h 2-consecutive-SL pause latch upon operator confirmation (`./bin/v9 resume --confirm-sl-review`).
func (m *Manager) ConfirmSlStreakReview() (contracts.AccountState, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	nowMs := time.Now().UTC().UnixMilli()
	nowIso := time.UnixMilli(nowMs).UTC().Format("2006-01-02T15:04:05.000Z")
	meta := m.loadMetaLocked()
	positions, _ := m.loadPositionsLocked()
	usedMgn := sumPositionsMarginUsd(positions)

	meta.SlStreakPaused = false
	meta.SlStreakClearedAtMs = nowMs
	if err := m.saveMetaLocked(meta); err != nil {
		return contracts.AccountState{}, err
	}
	_ = appendTextFile(m.journalPath(), fmt.Sprintf("\n- [%s] **OPERATOR RESUME** `--confirm-sl-review` confirmed; `slStreakPaused` cleared.\n", nowIso))
	acct := m.computeNavAndSentinelLocked(&meta, meta.LastTotalEqUsd, meta.LastAvailUsdtUsd, usedMgn, nowMs)
	return acct, nil
}

// RecordPendingExitReason tags an open position with the exact exitReason (e.g. ADMIT_WRONG_TIME_STALL, DD_20PCT_EMERGENCY_FLATTEN)
// prior to or immediately after close submission so Reconcile writes 100% accurate exitReason into trades.jsonl, order_intents.json, and journal/trades.md.
func (m *Manager) RecordPendingExitReason(instId string, reason string, exitOrdId string) error {
	m.mu.Lock()
	defer m.mu.Unlock()

	targetInst := strings.ToUpper(strings.TrimSpace(instId))
	cleanReason := strings.TrimSpace(reason)
	if targetInst == "" || cleanReason == "" {
		return nil
	}

	meta := m.loadMetaLocked()
	meta.ExitReasonByInst[targetInst] = cleanReason
	if strings.TrimSpace(exitOrdId) != "" {
		meta.ExitOrdIdByInst[targetInst] = strings.TrimSpace(exitOrdId)
	}
	_ = m.saveMetaLocked(meta)

	positions, err := m.loadPositionsLocked()
	if err == nil {
		changed := false
		for i := range positions {
			if positions[i].InstId == targetInst || positions[i].InstId == targetInst+"-USDT-SWAP" {
				positions[i].ExitReason = cleanReason
				changed = true
			}
		}
		if changed {
			_ = m.savePositionsLocked(positions)
		}
	}
	return nil
}

type matchedSlCoverage struct {
	CoveredContracts float64
	PrimaryAlgoId    string
	AllAlgoIds       []string
	PrimarySlPx      float64
	PrimaryTpPx      *float64
}

func matchLiveSlCoverage(instId string, posSide string, posContracts float64, algoOrders []map[string]any) matchedSlCoverage {
	expectedCloseSide := "sell"
	if posSide == "short" {
		expectedCloseSide = "buy"
	}
	var out matchedSlCoverage
	seenAlgo := map[string]bool{}
	bestAlgoSz := -1.0

	for _, ao := range algoOrders {
		if asString(ao["instId"]) != instId {
			continue
		}
		state := strings.ToLower(asString(ao["state"]))
		if state != "live" && state != "effective" {
			continue
		}
		// Must be reduce-only or full closeFraction conditional order.
		reduceOnly := asBool(ao["reduceOnly"])
		closeFrac := asFloat(ao["closeFraction"])
		if !reduceOnly && closeFrac <= 0 {
			continue
		}
		algoSide := strings.ToLower(asString(ao["side"]))
		if algoSide != "" && algoSide != expectedCloseSide {
			continue
		}
		// Enforce mark-price SL trigger type when specified (Immutable Floor 1: slTriggerPxType == "mark").
		trigType := strings.ToLower(asString(ao["slTriggerPxType"]))
		if trigType != "" && trigType != "mark" {
			continue
		}

		algoId := asString(ao["algoId"])
		if algoId != "" {
			if seenAlgo[algoId] {
				continue
			}
			seenAlgo[algoId] = true
		}

		slPx := asFloat(ao["slTriggerPx"])
		if slPx <= 0 {
			if strings.ToLower(asString(ao["ordType"])) == "conditional" || strings.ToLower(asString(ao["ordType"])) == "oco" {
				slPx = asFloat(ao["slTriggerPx"])
			}
		}
		tpPx := asFloat(ao["tpTriggerPx"])
		if tpPx > 0 && out.PrimaryTpPx == nil {
			tpCopy := tpPx
			out.PrimaryTpPx = &tpCopy
		}
		if slPx <= 0 {
			continue
		}

		if algoId != "" {
			out.AllAlgoIds = append(out.AllAlgoIds, algoId)
		}

		sz := asFloat(ao["sz"])
		if sz <= 0 && closeFrac > 0 {
			sz = posContracts * closeFrac
		} else if sz <= 0 && posContracts > 0 {
			sz = posContracts
		}
		out.CoveredContracts += sz
		if sz > bestAlgoSz {
			bestAlgoSz = sz
			out.PrimaryAlgoId = algoId
			out.PrimarySlPx = slPx
		}
	}
	return out
}

type matchedExitSummary struct {
	Found     bool
	ClosedSz  float64
	ExitVwap  float64
	FillPnl   float64
	ExitFees  float64
	EntryFees float64
	ExitOrdId string
}

func matchFillsForClosedPosition(prev contracts.TrackedPosition, recentFills []map[string]any, savedEntryFee float64) matchedExitSummary {
	closeSide := "sell"
	openSide := "buy"
	if prev.Side == "short" {
		closeSide = "buy"
		openSide = "sell"
	}

	var res matchedExitSummary
	seenExitKey := map[string]bool{}
	seenEntryKey := map[string]bool{}
	weightedPxSum := 0.0
	matchedEntryFee := 0.0
	hasEntryFill := false

	// Cutoff: fills occurring at or after position opened (with 10s clock-skew grace).
	minExitTs := prev.OpenedAtMs - 10_000
	if prev.OpenedAtMs <= 0 {
		minExitTs = 0
	}

	for _, rf := range recentFills {
		if asString(rf["instId"]) != prev.InstId {
			continue
		}
		fSide := strings.ToLower(asString(rf["side"]))
		fTs := asInt64(rf["fillTime"])
		if fTs <= 0 {
			fTs = asInt64(rf["ts"])
		}
		key := asString(rf["billId"])
		if key == "" {
			key = asString(rf["tradeId"]) + ":" + asString(rf["ordId"]) + ":" + strconv.FormatInt(fTs, 10)
		}

		if fSide == closeSide {
			if minExitTs > 0 && fTs > 0 && fTs < minExitTs {
				continue
			}
			if key != "" && seenExitKey[key] {
				continue
			}
			if key != "" {
				seenExitKey[key] = true
			}
			sz := math.Abs(asFloat(rf["fillSz"]))
			px := asFloat(rf["fillPx"])
			if sz <= 0 || px <= 0 {
				continue
			}
			res.Found = true
			res.ClosedSz += sz
			weightedPxSum += sz * px
			res.FillPnl += asFloat(rf["fillPnl"])
			res.ExitFees += asFloat(rf["fee"])
			if res.ExitOrdId == "" {
				res.ExitOrdId = asString(rf["ordId"])
			}
		} else if fSide == openSide {
			if prev.OpenedAtMs > 0 && fTs > 0 && math.Abs(float64(fTs-prev.OpenedAtMs)) > 180_000 {
				continue
			}
			if key != "" && seenEntryKey[key] {
				continue
			}
			if key != "" {
				seenEntryKey[key] = true
			}
			hasEntryFill = true
			matchedEntryFee += asFloat(rf["fee"])
		}
	}

	if res.Found && res.ClosedSz > 0 {
		res.ExitVwap = weightedPxSum / res.ClosedSz
	}
	if hasEntryFill {
		res.EntryFees = matchedEntryFee
	} else if savedEntryFee != 0 {
		res.EntryFees = savedEntryFee
	}
	return res
}

func scanEntryFeesFromRecentFills(instId string, posSide string, openedAtMs int64, recentFills []map[string]any) (float64, bool) {
	openSide := "buy"
	if posSide == "short" {
		openSide = "sell"
	}
	seen := map[string]bool{}
	feeSum := 0.0
	found := false
	for _, rf := range recentFills {
		if asString(rf["instId"]) != instId {
			continue
		}
		if strings.ToLower(asString(rf["side"])) != openSide {
			continue
		}
		fTs := asInt64(rf["fillTime"])
		if fTs <= 0 {
			fTs = asInt64(rf["ts"])
		}
		if openedAtMs > 0 && fTs > 0 && math.Abs(float64(fTs-openedAtMs)) > 300_000 {
			continue
		}
		key := asString(rf["billId"])
		if key == "" {
			key = asString(rf["tradeId"]) + ":" + asString(rf["ordId"])
		}
		if key != "" {
			if seen[key] {
				continue
			}
			seen[key] = true
		}
		feeSum += asFloat(rf["fee"])
		found = true
	}
	return feeSum, found
}

// Reconcile diffs live OKX account state against tracked positions, preserves immutable InitialRiskDistPx (P14),
// syncs split-child SlAlgoIds, auto-journals closed positions with full Section 3.4 provenance into trades.jsonl,
// order_intents.json, and journal/trades.md, purges ghost theses (P22), and updates V10 circuit-breaker latches.
func (m *Manager) Reconcile(
	bundle *okxexec.RawAccountBundle,
	quotes map[string]contracts.LiveQuote,
) (contracts.AccountState, []contracts.TrackedPosition, []contracts.WakeEvent, error) {
	m.mu.Lock()
	defer m.mu.Unlock()

	nowMs := time.Now().UTC().UnixMilli()
	nowIso := time.UnixMilli(nowMs).UTC().Format("2006-01-02T15:04:05.000Z")

	meta := m.loadMetaLocked()
	prevList, _ := m.loadPositionsLocked()
	prevByInst := make(map[string]contracts.TrackedPosition, len(prevList))
	for _, p := range prevList {
		prevByInst[p.InstId] = p
	}

	if bundle == nil {
		usedMgn := sumPositionsMarginUsd(prevList)
		acct := m.computeNavAndSentinelLocked(&meta, 0, 0, usedMgn, nowMs)
		return acct, prevList, []contracts.WakeEvent{}, errors.New("nil RawAccountBundle passed to Reconcile")
	}

	activeGenomeId, activeGeneration := m.readActiveGenomeVersionLocked()

	// Load existing active_theses.json before modifying so legacy initialRiskDist / options are available if needed.
	thesesDoc := m.loadActiveThesesDocLocked()
	oldActivePerps, _ := thesesDoc["activePerps"].(map[string]any)

	// Extract in-flight opening order symbols (P09 exact slot reservation).
	inFlightSet := map[string]bool{}
	var inFlightSymbols []string
	for _, oo := range bundle.OpenOrders {
		instId := asString(oo["instId"])
		if instId == "" {
			continue
		}
		if asBool(oo["reduceOnly"]) {
			continue
		}
		st := strings.ToLower(asString(oo["state"]))
		if st == "" || st == "live" || st == "partially_filled" {
			if !inFlightSet[instId] {
				inFlightSet[instId] = true
				inFlightSymbols = append(inFlightSymbols, instId)
			}
		}
	}
	sort.Strings(inFlightSymbols)
	if inFlightSymbols == nil {
		inFlightSymbols = []string{}
	}

	// Parse currently open exchange swap positions (pos != 0).
	type liveExchPos struct {
		InstId    string
		Side      string
		Contracts float64
		EntryPx   float64
		MarkPx    float64
		MarginUsd float64
		Leverage  int
		LiqPx     float64
		UplUsd    float64
		CTimeMs   int64
	}
	liveByInst := map[string]liveExchPos{}
	var liveOrder []string

	for _, rp := range bundle.Positions {
		posVal := asFloat(rp["pos"])
		if math.Abs(posVal) < 1e-12 {
			continue
		}
		instId := asString(rp["instId"])
		if instId == "" {
			continue
		}
		posSide := strings.ToLower(asString(rp["posSide"]))
		side := "long"
		if posSide == "short" || ((posSide == "" || posSide == "net") && posVal < 0) {
			side = "short"
		}
		contractsQty := math.Abs(posVal)
		entryPx := asFloat(rp["avgPx"])
		markPx := asFloat(rp["markPx"])
		if q, ok := quotes[instId]; ok {
			if q.MarkPx > 0 {
				markPx = q.MarkPx
			} else if markPx <= 0 && q.LastPx > 0 {
				markPx = q.LastPx
			}
		}
		if markPx <= 0 {
			markPx = entryPx
		}
		lever := int(math.Round(asFloat(rp["lever"])))
		if lever <= 0 {
			if m.cfg != nil && m.cfg.Trading.DefaultLeverage > 0 {
				lever = m.cfg.Trading.DefaultLeverage
			} else {
				lever = 5
			}
		}
		marginUsd := asFloat(rp["margin"])
		if marginUsd <= 0 {
			marginUsd = asFloat(rp["imr"])
		}
		if marginUsd <= 0 {
			marginUsd = asFloat(rp["marginUsd"])
		}
		if marginUsd <= 0 && entryPx > 0 && lever > 0 {
			spec := getInstSpec(instId)
			marginUsd = (contractsQty * spec.CtVal * entryPx) / float64(lever)
		}
		liqPx := asFloat(rp["liqPx"])
		uplUsd := asFloat(rp["upl"])
		if uplUsd == 0 && rp["uplUsd"] != nil {
			uplUsd = asFloat(rp["uplUsd"])
		}
		cTimeMs := asInt64(rp["cTime"])

		if _, exists := liveByInst[instId]; !exists {
			liveOrder = append(liveOrder, instId)
		}
		liveByInst[instId] = liveExchPos{
			InstId:    instId,
			Side:      side,
			Contracts: contractsQty,
			EntryPx:   entryPx,
			MarkPx:    markPx,
			MarginUsd: marginUsd,
			Leverage:  lever,
			LiqPx:     liqPx,
			UplUsd:    uplUsd,
			CTimeMs:   cTimeMs,
		}
	}
	sort.Strings(liveOrder)

	var wakeEvents []contracts.WakeEvent
	closedCount := 0

	// Helper to reconcile a closed position (either disappeared or flipped direction).
	processClosedPosition := func(prev contracts.TrackedPosition) {
		closedCount++
		savedFee := meta.EntryFeeByInst[prev.InstId]
		fillMatch := matchFillsForClosedPosition(prev, bundle.RecentFills, savedFee)

		spec := getInstSpec(prev.InstId)
		sign := 1.0
		if prev.Side == "short" {
			sign = -1.0
		}

		origContracts := meta.InitialContracts[prev.InstId]
		if origContracts < prev.Contracts {
			origContracts = prev.Contracts
		}
		if fillMatch.Found && fillMatch.ClosedSz > origContracts {
			origContracts = fillMatch.ClosedSz
		}
		if origContracts <= 0 {
			origContracts = prev.Contracts
		}

		exitPx := prev.MarkPx
		if q, ok := quotes[prev.InstId]; ok && q.MarkPx > 0 {
			exitPx = q.MarkPx
		}
		if exitPx <= 0 {
			exitPx = prev.EntryPx
		}

		closedSz := prev.Contracts
		var fillPnl, fees, netPnl float64
		exitOrdId := strings.TrimSpace(meta.ExitOrdIdByInst[prev.InstId])

		if fillMatch.Found && fillMatch.ClosedSz > 0 {
			closedSz = fillMatch.ClosedSz
			exitPx = fillMatch.ExitVwap
			fillPnl = fillMatch.FillPnl
			if math.Abs(fillPnl) < 1e-12 && math.Abs(exitPx-prev.EntryPx) > 1e-9 {
				fillPnl = sign * (exitPx - prev.EntryPx) * closedSz * spec.CtVal
			}
			fees = fillMatch.EntryFees + fillMatch.ExitFees
			netPnl = fillPnl + fees
			if fillMatch.ExitOrdId != "" {
				exitOrdId = fillMatch.ExitOrdId
			}
		} else {
			fillPnl = sign * (exitPx - prev.EntryPx) * closedSz * spec.CtVal
			fees = savedFee
			netPnl = fillPnl + fees
		}

		rDist := prev.InitialRiskDistPx
		if rDist <= 0 && prev.EntryPx > 0 {
			rDist = prev.EntryPx * 0.025
		}
		stopDistPct := prev.StopDistPct
		if stopDistPct <= 0 && prev.EntryPx > 0 && rDist > 0 {
			stopDistPct = rDist / prev.EntryPx
		}
		initialRiskUsd := origContracts * spec.CtVal * rDist
		entryRiskPct := prev.EntryRiskPct
		if entryRiskPct <= 0 && initialRiskUsd > 0 {
			eqRef := bundle.TotalEqUsd
			if meta.LastTotalEqUsd > 0 {
				eqRef = meta.LastTotalEqUsd
			}
			if eqRef > 0 {
				entryRiskPct = initialRiskUsd / eqRef
			}
		}

		realizedR := 0.0
		if initialRiskUsd > 1e-9 {
			realizedR = netPnl / initialRiskUsd
		}

		bestPx := prev.BestPx
		if bestPx <= 0 {
			bestPx = prev.EntryPx
		}
		mfeR := 0.0
		if rDist > 1e-9 {
			mfeR = math.Max(0.0, sign*(bestPx-prev.EntryPx)/rDist)
		}

		holdHours := 0.0
		if prev.OpenedAtMs > 0 && nowMs > prev.OpenedAtMs {
			holdHours = float64(nowMs-prev.OpenedAtMs) / 3_600_000.0
		}

		genomeId := strings.TrimSpace(prev.GenomeId)
		genNum := prev.Generation
		if genomeId == "" {
			genomeId = activeGenomeId
			genNum = activeGeneration
		}
		if genNum == 0 {
			genNum = 1
		}

		entryReason := strings.TrimSpace(prev.EntryReason)
		if entryReason == "" {
			entryReason = "autonomous signal entry"
		}

		exitReason := strings.TrimSpace(prev.ExitReason)
		if exitReason == "" {
			exitReason = strings.TrimSpace(meta.ExitReasonByInst[prev.InstId])
		}
		if exitReason == "" {
			// Classify factual exchange trigger reason when closed without a pending CLI/pilot close reason.
			slHit := false
			if prev.CurrentSlPx > 0 && exitPx > 0 {
				tol := math.Max(spec.TickSz*4.0, prev.EntryPx*0.003)
				if (prev.Side == "long" && exitPx <= prev.CurrentSlPx+tol) ||
					(prev.Side == "short" && exitPx >= prev.CurrentSlPx-tol) {
					slHit = true
				}
			}
			if slHit {
				if netPnl >= 0 {
					exitReason = "TRAILING_PROFIT_SL_HIT"
				} else {
					exitReason = "EXCHANGE_STOP_LOSS_HIT"
				}
			} else if netPnl < 0 {
				exitReason = "EXCHANGE_STOP_LOSS_HIT"
			} else {
				exitReason = "EXCHANGE_POSITION_CLOSED"
			}
		}

		lever := prev.Leverage
		if lever <= 0 {
			lever = 5
		}
		_, slAlgoIds := normalizeSlAlgoIds(prev.SlAlgoId, prev.SlAlgoIds)
		entryOrdId := meta.EntryOrdIdByInst[prev.InstId]
		entryClOrdId := meta.EntryClOrdByInst[prev.InstId]

		rec := ClosedTradeRecord{
			ClosedAtMs:        nowMs,
			ClosedAtIso:       nowIso,
			OpenedAtMs:        prev.OpenedAtMs,
			InstId:            prev.InstId,
			Side:              prev.Side,
			Profile:           prev.Profile,
			Contracts:         closedSz,
			Leverage:          lever,
			MarginUsd:         prev.MarginUsd,
			EntryRiskPct:      entryRiskPct,
			StopDistPct:       stopDistPct,
			EntryPx:           prev.EntryPx,
			ExitPx:            exitPx,
			BestPx:            bestPx,
			WorstPx:           prev.WorstPx,
			FinalSlPx:         prev.CurrentSlPx,
			InitialRiskDistPx: rDist,
			InitialRiskUsd:    initialRiskUsd,
			FillPnl:           fillPnl,
			Fees:              fees,
			NetPnl:            netPnl,
			RealizedR:         realizedR,
			MfeR:              mfeR,
			GenomeId:          genomeId,
			Generation:        genNum,
			SetupFamily:       prev.SetupFamily,
			IsAPlus:           prev.IsAPlus,
			SlAlgoIds:         slAlgoIds,
			EntryOrdId:        entryOrdId,
			EntryClOrdId:      entryClOrdId,
			ExitOrdId:         exitOrdId,
			EntryReason:       entryReason,
			ExitReason:        exitReason,
		}
		rec.IsStopLoss = isStopLossTradeRecord(rec)
		_ = appendJsonlLine(m.tradesJsonlPath(), rec)
		m.recentClosedQueue = append(m.recentClosedQueue, rec)
		if len(m.recentClosedQueue) > 64 {
			m.recentClosedQueue = append([]ClosedTradeRecord(nil), m.recentClosedQueue[len(m.recentClosedQueue)-64:]...)
		}

		// Keep state/order_intents.json 100% consistent with closed trade reconciliation.
		if entryClOrdId != "" {
			okxOpenSide := "buy"
			if prev.Side == "short" {
				okxOpenSide = "sell"
			}
			_ = m.upsertOrderIntentLocked(OrderIntentRecord{
				ClOrdId:         entryClOrdId,
				InstId:          prev.InstId,
				Sleeve:          "PERP",
				Side:            okxOpenSide,
				PosSide:         prev.Side,
				OrdType:         "limit",
				IntentClass:     "RISK_INCREASING",
				Action:          "OPEN_PERP",
				ReduceOnly:      false,
				Status:          "CLOSED",
				TargetContracts: closedSz,
				FilledContracts: closedSz,
				FilledVwap:      prev.EntryPx,
				ExitPx:          exitPx,
				FeesUsdSigned:   fees,
				RealizedNetPnl:  netPnl,
				RealizedR:       realizedR,
				LimitTick:       prev.EntryPx,
				StopTick:        prev.CurrentSlPx,
				StopDistPx:      rDist,
				StopDistPct:     stopDistPct,
				RiskPct:         entryRiskPct,
				Leverage:        lever,
				MarginUsd:       prev.MarginUsd,
				MaxRiskUsd:      initialRiskUsd,
				GenomeId:        genomeId,
				Generation:      genNum,
				EntryReason:     entryReason,
				ExitReason:      exitReason,
				ExchangeOrdId:   entryOrdId,
				ExitOrdId:       exitOrdId,
				AlgoId:          prev.SlAlgoId,
				SlAlgoIds:       slAlgoIds,
				CreatedAtMs:     prev.OpenedAtMs,
				UpdatedAtMs:     nowMs,
				ReconciledAtMs:  nowMs,
			}, nowMs, nowIso)
		} else {
			synthCloseId := fmt.Sprintf("v10c%d%s", nowMs, strings.Split(prev.InstId, "-")[0])
			if len(synthCloseId) > 32 {
				synthCloseId = synthCloseId[:32]
			}
			okxCloseSide := "sell"
			if prev.Side == "short" {
				okxCloseSide = "buy"
			}
			_ = m.upsertOrderIntentLocked(OrderIntentRecord{
				ClOrdId:         synthCloseId,
				InstId:          prev.InstId,
				Sleeve:          "PERP",
				Side:            okxCloseSide,
				PosSide:         prev.Side,
				OrdType:         "market",
				IntentClass:     "RISK_REDUCING",
				Action:          "CLOSE_PERP",
				ReduceOnly:      true,
				Status:          "FILLED",
				TargetContracts: closedSz,
				FilledContracts: closedSz,
				FilledVwap:      exitPx,
				ExitPx:          exitPx,
				FeesUsdSigned:   fees,
				RealizedNetPnl:  netPnl,
				RealizedR:       realizedR,
				LimitTick:       prev.EntryPx,
				StopTick:        prev.CurrentSlPx,
				StopDistPx:      rDist,
				StopDistPct:     stopDistPct,
				RiskPct:         entryRiskPct,
				Leverage:        lever,
				MarginUsd:       prev.MarginUsd,
				MaxRiskUsd:      initialRiskUsd,
				GenomeId:        genomeId,
				Generation:      genNum,
				EntryReason:     entryReason,
				ExitReason:      exitReason,
				ExchangeOrdId:   exitOrdId,
				ExitOrdId:       exitOrdId,
				AlgoId:          prev.SlAlgoId,
				SlAlgoIds:       slAlgoIds,
				CreatedAtMs:     nowMs,
				UpdatedAtMs:     nowMs,
				ReconciledAtMs:  nowMs,
			}, nowMs, nowIso)
		}

		// Plain-fact, zero-hype Markdown journal record with all mandatory V10 Section 3.4 fields.
		ordNote := "n/a"
		if exitOrdId != "" {
			ordNote = exitOrdId
		}
		algoListNote := "none"
		if len(slAlgoIds) > 0 {
			algoListNote = strings.Join(slAlgoIds, ",")
		}
		md := fmt.Sprintf(
			"\n## %s | CLOSED | %s %s (%+.2fR | net %+.2f USD)\n"+
				"- **开仓理由 (`entryReason`)**: %s\n"+
				"- **离场理由 (`exitReason`)**: %s\n"+
				"- **生效参数版本 (`genomeId`)**: `%s` (gen `%d`)\n"+
				"- **风险与杠杆 (`riskPct` / `leverage` / `stopDist`)**: riskPct=`%.2f%%` (`1R = $%.2f`), leverage=`%dx isolated` (margin=`$%.2f`), stopDistPx=`%.6g` (stopDistPct=`%.2f%%`).\n"+
				"- **成交与对账 (`Execution`)**: %s `%.6g` contracts, entry=`%.6g`, exitVWAP=`%.6g` (`exitOrdId: %s`, `entryClOrdId: %s`), finalSlPx=`%.6g` (`slAlgoIds: %s`), bestPx=`%.6g` (`MFE %+.2fR`), profile=`%s`, held=`%.2fh`.\n"+
				"- **已实现盈亏 (`Realized PnL`)**: fillPnl=`%+.4f`, fees=`%+.4f`, netPnl=`%+.4f` (`%+.2fR`).\n",
			nowIso, prev.InstId, strings.ToUpper(prev.Side), realizedR, netPnl,
			entryReason,
			exitReason,
			genomeId, genNum,
			entryRiskPct*100.0, initialRiskUsd, lever, prev.MarginUsd, rDist, stopDistPct*100.0,
			strings.ToUpper(prev.Side), closedSz, prev.EntryPx, exitPx, ordNote, entryClOrdId, prev.CurrentSlPx, algoListNote, bestPx, mfeR, prev.Profile, holdHours,
			fillPnl, fees, netPnl, realizedR,
		)
		_ = appendTextFile(m.journalPath(), md)

		delete(meta.InitialContracts, prev.InstId)
		delete(meta.EntryFeeByInst, prev.InstId)
		delete(meta.EntryOrdIdByInst, prev.InstId)
		delete(meta.EntryClOrdByInst, prev.InstId)
		delete(meta.ExitReasonByInst, prev.InstId)
		delete(meta.ExitOrdIdByInst, prev.InstId)

		wakeEvents = append(wakeEvents, contracts.WakeEvent{
			TsMs:     nowMs,
			TsIso:    nowIso,
			Kind:     "POSITION_CLOSED",
			Priority: "HIGH",
			InstId:   prev.InstId,
			Summary: fmt.Sprintf(
				"POSITION_CLOSED %s %s sz=%.6g entry=%.6g exit=%.6g fillPnl=%+.2f fees=%+.2f netPnl=%+.2f (%+.2fR) exitReason=%s genome=%s",
				prev.InstId, strings.ToUpper(prev.Side), closedSz, prev.EntryPx, exitPx, fillPnl, fees, netPnl, realizedR, exitReason, genomeId,
			),
		})
	}

	// 1. Detect closed or direction-flipped positions from prevList.
	for _, prev := range prevList {
		live, stillOpen := liveByInst[prev.InstId]
		if !stillOpen || live.Side != prev.Side {
			processClosedPosition(prev)
		}
	}

	// 2. Build updated active TrackedPosition list for all live exchange positions.
	activePositions := make([]contracts.TrackedPosition, 0, len(liveOrder))
	for _, instId := range liveOrder {
		live := liveByInst[instId]
		slMatch := matchLiveSlCoverage(instId, live.Side, live.Contracts, bundle.AlgoOrders)
		prev, hadPrev := prevByInst[instId]

		if hadPrev && prev.Side == live.Side {
			// Preserve IMMUTABLE InitialRiskDistPx (P14 Fix!).
			initRiskDist := prev.InitialRiskDistPx
			if initRiskDist <= 0 {
				if slMatch.PrimarySlPx > 0 && math.Abs(live.EntryPx-slMatch.PrimarySlPx) > 1e-8 {
					initRiskDist = math.Abs(live.EntryPx - slMatch.PrimarySlPx)
				} else {
					initRiskDist = live.EntryPx * 0.025
				}
			}

			stopDistPct := prev.StopDistPct
			if stopDistPct <= 0 && live.EntryPx > 0 && initRiskDist > 0 {
				stopDistPct = initRiskDist / live.EntryPx
			}

			entryRiskPct := prev.EntryRiskPct
			if entryRiskPct <= 0 && bundle.TotalEqUsd > 0 && initRiskDist > 0 {
				spec := getInstSpec(instId)
				entryRiskPct = (live.Contracts * spec.CtVal * initRiskDist) / bundle.TotalEqUsd
			}

			bestPx := prev.BestPx
			worstPx := prev.WorstPx
			if live.Side == "long" {
				if live.EntryPx > bestPx {
					bestPx = live.EntryPx
				}
				if live.MarkPx > bestPx {
					bestPx = live.MarkPx
				}
				if worstPx <= 0 || live.EntryPx < worstPx {
					worstPx = live.EntryPx
				}
				if live.MarkPx > 0 && live.MarkPx < worstPx {
					worstPx = live.MarkPx
				}
			} else {
				if bestPx <= 0 || (live.EntryPx > 0 && live.EntryPx < bestPx) {
					bestPx = live.EntryPx
				}
				if live.MarkPx > 0 && live.MarkPx < bestPx {
					bestPx = live.MarkPx
				}
				if live.EntryPx > worstPx {
					worstPx = live.EntryPx
				}
				if live.MarkPx > worstPx {
					worstPx = live.MarkPx
				}
			}

			curSlPx := prev.CurrentSlPx
			if slMatch.PrimarySlPx > 0 {
				curSlPx = slMatch.PrimarySlPx
			}
			curTpPx := prev.CurrentTpPx
			if slMatch.PrimaryTpPx != nil {
				curTpPx = slMatch.PrimaryTpPx
			}

			slPrimary := slMatch.PrimaryAlgoId
			slAll := slMatch.AllAlgoIds
			if len(slAll) == 0 && len(bundle.AlgoOrders) == 0 && prev.SlCoveredContracts > 0 {
				// If AlgoOrders was empty on a partial query, only keep live match (0 coverage triggers P0 repair cleanly).
			}
			slPrimary, slAll = normalizeSlAlgoIds(slPrimary, slAll)

			profile := prev.Profile
			if profile == "" {
				profile = m.defaultProfile()
			}
			openedAt := prev.OpenedAtMs
			if openedAt <= 0 {
				if live.CTimeMs > 0 {
					openedAt = live.CTimeMs
				} else {
					openedAt = nowMs
				}
			}
			stallLimit := prev.StallHoursLimit
			if stallLimit <= 0 {
				stallLimit = 16.0
			}
			genomeId := prev.GenomeId
			genNum := prev.Generation
			if genomeId == "" {
				genomeId = activeGenomeId
				genNum = activeGeneration
			}

			if meta.InitialContracts[instId] <= 0 {
				meta.InitialContracts[instId] = math.Max(prev.Contracts, live.Contracts)
			} else if live.Contracts > meta.InitialContracts[instId] {
				meta.InitialContracts[instId] = live.Contracts
			}
			if meta.EntryFeeByInst[instId] == 0 {
				if ef, ok := scanEntryFeesFromRecentFills(instId, live.Side, openedAt, bundle.RecentFills); ok {
					meta.EntryFeeByInst[instId] = ef
				}
			}

			activePositions = append(activePositions, contracts.TrackedPosition{
				InstId:             instId,
				Side:               live.Side,
				Contracts:          live.Contracts,
				EntryPx:            live.EntryPx,
				MarkPx:             live.MarkPx,
				MarginUsd:          live.MarginUsd,
				Leverage:           live.Leverage,
				LiqPx:              live.LiqPx,
				UplUsd:             live.UplUsd,
				CurrentSlPx:        curSlPx,
				CurrentTpPx:        curTpPx,
				InitialRiskDistPx:  initRiskDist,
				StopDistPct:        stopDistPct,
				EntryRiskPct:       entryRiskPct,
				BestPx:             bestPx,
				WorstPx:            worstPx,
				SlCoveredContracts: slMatch.CoveredContracts,
				SlAlgoId:           slPrimary,
				SlAlgoIds:          slAll,
				PartialHarvestDone: prev.PartialHarvestDone,
				OpenedAtMs:         openedAt,
				Profile:            profile,
				StallHoursLimit:    stallLimit,
				CustomWakeAbovePx:  prev.CustomWakeAbovePx,
				CustomWakeBelowPx:  prev.CustomWakeBelowPx,
				GenomeId:           genomeId,
				Generation:         genNum,
				SetupFamily:        prev.SetupFamily,
				IsAPlus:            prev.IsAPlus,
				EntryReason:        prev.EntryReason,
				ExitReason:         prev.ExitReason,
			})
		} else {
			// Adopt untracked exchange position.
			slPx := slMatch.PrimarySlPx
			initRiskDist := 0.0
			if oldMap, ok := oldActivePerps[instId].(map[string]any); ok {
				if d := asFloat(oldMap["initialRiskDist"]); d > 0 {
					initRiskDist = d
				}
			}
			if initRiskDist <= 0 {
				if slPx > 0 && math.Abs(live.EntryPx-slPx) > 1e-8 {
					initRiskDist = math.Abs(live.EntryPx - slPx)
				} else {
					initRiskDist = live.EntryPx * 0.025
				}
			}

			stopDistPct := 0.0
			if live.EntryPx > 0 {
				stopDistPct = initRiskDist / live.EntryPx
			}
			entryRiskPct := 0.0
			if bundle.TotalEqUsd > 0 {
				spec := getInstSpec(instId)
				entryRiskPct = (live.Contracts * spec.CtVal * initRiskDist) / bundle.TotalEqUsd
			}

			bestPx := live.MarkPx
			worstPx := live.MarkPx
			if live.Side == "long" {
				bestPx = math.Max(live.EntryPx, live.MarkPx)
				worstPx = math.Min(live.EntryPx, live.MarkPx)
			} else {
				bestPx = math.Min(live.EntryPx, live.MarkPx)
				worstPx = math.Max(live.EntryPx, live.MarkPx)
			}

			openedAt := live.CTimeMs
			if openedAt <= 0 {
				openedAt = nowMs
			}
			meta.InitialContracts[instId] = live.Contracts
			if ef, ok := scanEntryFeesFromRecentFills(instId, live.Side, openedAt, bundle.RecentFills); ok {
				meta.EntryFeeByInst[instId] = ef
			}
			slPrimary, slAll := normalizeSlAlgoIds(slMatch.PrimaryAlgoId, slMatch.AllAlgoIds)

			activePositions = append(activePositions, contracts.TrackedPosition{
				InstId:             instId,
				Side:               live.Side,
				Contracts:          live.Contracts,
				EntryPx:            live.EntryPx,
				MarkPx:             live.MarkPx,
				MarginUsd:          live.MarginUsd,
				Leverage:           live.Leverage,
				LiqPx:              live.LiqPx,
				UplUsd:             live.UplUsd,
				CurrentSlPx:        slPx,
				CurrentTpPx:        slMatch.PrimaryTpPx,
				InitialRiskDistPx:  initRiskDist,
				StopDistPct:        stopDistPct,
				EntryRiskPct:       entryRiskPct,
				BestPx:             bestPx,
				WorstPx:            worstPx,
				SlCoveredContracts: slMatch.CoveredContracts,
				SlAlgoId:           slPrimary,
				SlAlgoIds:          slAll,
				PartialHarvestDone: false,
				OpenedAtMs:         openedAt,
				Profile:            m.defaultProfile(),
				StallHoursLimit:    16.0,
				GenomeId:           activeGenomeId,
				Generation:         activeGeneration,
				EntryReason:        "adopted exchange position",
			})
		}
	}

	// Persist positions.json atomically.
	if err := m.savePositionsLocked(activePositions); err != nil {
		return contracts.AccountState{}, activePositions, wakeEvents, err
	}

	usedMarginUsd := sumPositionsMarginUsd(activePositions)

	// Compute updated TWR NAV, circuit-breaker latches & sentinel flags.
	acct := m.computeNavAndSentinelLocked(&meta, bundle.TotalEqUsd, bundle.AvailUsdtUsd, usedMarginUsd, nowMs)
	acct.InFlightOpenSymbols = inFlightSymbols
	_ = m.saveMetaLocked(meta)

	// 3. Fix P22 (Ghost Thesis Purge): synchronize memory/active_theses.json strictly to live activePositions.
	_ = m.syncActiveThesesLocked(thesesDoc, activePositions, closedCount, nowMs, nowIso)

	// 4. Write backward-compatible state/live_snapshot.json, state/heartbeat.json, and state/equity_history.jsonl.
	_ = m.writeLegacySnapshotsLocked(bundle, quotes, acct, meta.Units, activePositions, nowMs, nowIso)

	// 5. Persist any POSITION_CLOSED wake events with assigned Seq so they are never lost or duplicated.
	if len(wakeEvents) > 0 {
		_ = m.appendWakeEventsLocked(wakeEvents)
	}

	return acct, activePositions, wakeEvents, nil
}

func (m *Manager) loadActiveThesesDocLocked() map[string]any {
	path := filepath.Join(m.memoryDir(), "active_theses.json")
	doc := map[string]any{
		"updatedAt":          time.Now().UTC().Format("2006-01-02T15:04:05.000Z"),
		"activePerps":        map[string]any{},
		"activeOptions":      map[string]any{},
		"closedHistoryCount": 0,
	}
	if raw, err := os.ReadFile(path); err == nil && len(bytes.TrimSpace(raw)) > 0 {
		_ = json.Unmarshal(raw, &doc)
	}
	if doc["activeOptions"] == nil {
		doc["activeOptions"] = map[string]any{}
	}
	return doc
}

func (m *Manager) syncActiveThesesLocked(
	doc map[string]any,
	activePositions []contracts.TrackedPosition,
	newlyClosed int,
	nowMs int64,
	nowIso string,
) error {
	oldPerps, _ := doc["activePerps"].(map[string]any)
	newPerps := make(map[string]any, len(activePositions))

	for _, pos := range activePositions {
		entry := map[string]any{}
		if prevEntry, ok := oldPerps[pos.InstId].(map[string]any); ok {
			for k, v := range prevEntry {
				entry[k] = v
			}
		}
		openedIso := nowIso
		if pos.OpenedAtMs > 0 {
			openedIso = time.UnixMilli(pos.OpenedAtMs).UTC().Format("2006-01-02T15:04:05.000Z")
		}
		entry["instId"] = pos.InstId
		entry["kind"] = "perp"
		entry["side"] = pos.Side
		entry["openedAt"] = openedIso
		entry["pillar"] = pos.Profile
		entry["profile"] = pos.Profile
		entry["entryGenomeId"] = pos.GenomeId
		entry["generation"] = pos.Generation
		entry["initialRiskDist"] = pos.InitialRiskDistPx
		entry["stopDistPct"] = pos.StopDistPct
		entry["entryRiskPct"] = pos.EntryRiskPct
		entry["leverage"] = pos.Leverage
		entry["entryPx"] = pos.EntryPx
		entry["bestPx"] = pos.BestPx
		entry["bestPxObservedAtMs"] = nowMs
		entry["confirmedInvalidPx"] = pos.CurrentSlPx
		entry["confirmedInvalidPxObservedAtMs"] = nowMs
		if len(pos.SlAlgoIds) > 0 {
			entry["slAlgoIds"] = pos.SlAlgoIds
		}
		if pos.EntryReason != "" {
			entry["thesis"] = pos.EntryReason
		}
		newPerps[pos.InstId] = entry
	}

	prevClosedCount := int(asInt64(doc["closedHistoryCount"]))
	doc["updatedAt"] = nowIso
	doc["activePerps"] = newPerps // Empty {} when 0 open positions (P22 Fix!)
	if doc["activeOptions"] == nil {
		doc["activeOptions"] = map[string]any{}
	}
	doc["closedHistoryCount"] = prevClosedCount + newlyClosed

	return writeJsonAtomic(filepath.Join(m.memoryDir(), "active_theses.json"), doc)
}

func normalizeBalanceRaw(balanceRaw any, totalEqUsd float64, availUsdtUsd float64, nowMs int64, nowIso string) map[string]any {
	if m, ok := balanceRaw.(map[string]any); ok {
		if _, hasTrading := m["trading"]; hasTrading {
			return m
		}
		if dataArr, ok := m["data"].([]any); ok && len(dataArr) > 0 {
			if first, ok := dataArr[0].(map[string]any); ok {
				m = first
			}
		}
		cp := make(map[string]any, len(m)+1)
		for k, v := range m {
			cp[k] = v
		}
		cp["available"] = true
		return map[string]any{
			"trading": cp,
			"meta":    map[string]any{"requestedAt": nowIso, "partialFailure": false, "source": "v9-gateway"},
			"asOf":    nowMs,
		}
	}
	if arr, ok := balanceRaw.([]any); ok && len(arr) > 0 {
		if first, ok := arr[0].(map[string]any); ok {
			cp := make(map[string]any, len(first)+1)
			for k, v := range first {
				cp[k] = v
			}
			cp["available"] = true
			return map[string]any{
				"trading": cp,
				"meta":    map[string]any{"requestedAt": nowIso, "partialFailure": false, "source": "v9-gateway"},
				"asOf":    nowMs,
			}
		}
	}
	if arrMap, ok := balanceRaw.([]map[string]any); ok && len(arrMap) > 0 {
		cp := make(map[string]any, len(arrMap[0])+1)
		for k, v := range arrMap[0] {
			cp[k] = v
		}
		cp["available"] = true
		return map[string]any{
			"trading": cp,
			"meta":    map[string]any{"requestedAt": nowIso, "partialFailure": false, "source": "v9-gateway"},
			"asOf":    nowMs,
		}
	}
	eqStr := strconv.FormatFloat(totalEqUsd, 'f', 6, 64)
	availStr := strconv.FormatFloat(availUsdtUsd, 'f', 6, 64)
	return map[string]any{
		"trading": map[string]any{
			"available": true,
			"totalEq":   eqStr,
			"details": []map[string]any{
				{
					"ccy":     "USDT",
					"eq":      availStr,
					"eqUsd":   eqStr,
					"availEq": availStr,
				},
			},
		},
		"meta": map[string]any{"requestedAt": nowIso, "partialFailure": false, "source": "v9-gateway"},
		"asOf": nowMs,
	}
}

func (m *Manager) writeLegacySnapshotsLocked(
	bundle *okxexec.RawAccountBundle,
	quotes map[string]contracts.LiveQuote,
	acct contracts.AccountState,
	units float64,
	activePositions []contracts.TrackedPosition,
	nowMs int64,
	nowIso string,
) error {
	legacyDir := m.legacyStateDir()
	snapPath := filepath.Join(legacyDir, "live_snapshot.json")

	snap := map[string]any{}
	if raw, err := os.ReadFile(snapPath); err == nil && len(bytes.TrimSpace(raw)) > 0 {
		_ = json.Unmarshal(raw, &snap)
	}

	prevAsOf := asInt64(snap["asOf"])
	prevWritten := asInt64(snap["writtenAtMs"])
	effNowMs := nowMs
	if prevAsOf > effNowMs {
		effNowMs = prevAsOf
	}
	if prevWritten > effNowMs {
		effNowMs = prevWritten
	}
	effIso := time.UnixMilli(effNowMs).UTC().Format("2006-01-02T15:04:05.000Z")
	nextSeq := asInt64(snap["seq"]) + 1

	mode := "CRUISE"
	if len(activePositions) > 0 {
		mode = "BATTLE"
	}

	swapPositions := bundle.Positions
	if swapPositions == nil {
		swapPositions = []map[string]any{}
	}
	openOrders := bundle.OpenOrders
	if openOrders == nil {
		openOrders = []map[string]any{}
	}
	algoOrders := bundle.AlgoOrders
	if algoOrders == nil {
		algoOrders = []map[string]any{}
	}

	// Compute live open risk breakdown for dashboard & legacy tools (BE+ fee-adjusted zero-risk check).
	totalOpenRiskUsd := 0.0
	cryptoBetaLongUsd := 0.0
	cryptoBetaShortUsd := 0.0
	slUnknown := false
	riskDetails := make([]map[string]any, 0, len(activePositions))
	for _, pos := range activePositions {
		spec := getInstSpec(pos.InstId)
		posRiskUsd := 0.0
		if pos.SlCoveredContracts < pos.Contracts*0.999 || pos.CurrentSlPx <= 0 {
			slUnknown = true
			rDist := pos.InitialRiskDistPx
			if rDist <= 0 {
				rDist = pos.EntryPx * 0.025
			}
			posRiskUsd = pos.Contracts * spec.CtVal * rDist
		} else {
			feeBufPx := pos.EntryPx * 0.0013 // round-trip 10 bps fee + 3 bps stop slippage buffer
			var remDist float64
			if pos.Side == "long" {
				if pos.CurrentSlPx >= pos.EntryPx+feeBufPx {
					remDist = 0
				} else {
					remDist = math.Max(0, (pos.EntryPx+feeBufPx)-pos.CurrentSlPx)
				}
			} else {
				if pos.CurrentSlPx <= pos.EntryPx-feeBufPx {
					remDist = 0
				} else {
					remDist = math.Max(0, pos.CurrentSlPx-(pos.EntryPx-feeBufPx))
				}
			}
			posRiskUsd = pos.Contracts * spec.CtVal * remDist
		}
		totalOpenRiskUsd += posRiskUsd
		if spec.IsCryptoBeta {
			if pos.Side == "long" {
				cryptoBetaLongUsd += posRiskUsd
			} else {
				cryptoBetaShortUsd += posRiskUsd
			}
		}
		riskDetails = append(riskDetails, map[string]any{
			"instId":  pos.InstId,
			"side":    pos.Side,
			"riskUsd": posRiskUsd,
		})
	}

	eqDenom := acct.TotalEqUsd
	totalOpenRiskPct := 0.0
	cbLongPct := 0.0
	cbShortPct := 0.0
	if eqDenom > 0 {
		totalOpenRiskPct = totalOpenRiskUsd / eqDenom
		cbLongPct = cryptoBetaLongUsd / eqDenom
		cbShortPct = cryptoBetaShortUsd / eqDenom
	}

	tickersMap, _ := snap["tickersByInstId"].(map[string]any)
	if tickersMap == nil {
		tickersMap = map[string]any{}
	}
	for instId, q := range quotes {
		if q.LastPx <= 0 && q.MarkPx <= 0 {
			continue
		}
		lastPx := q.LastPx
		if lastPx <= 0 {
			lastPx = q.MarkPx
		}
		tickersMap[instId] = map[string]any{
			"instId":  instId,
			"last":    strconv.FormatFloat(lastPx, 'f', -1, 64),
			"bidPx":   strconv.FormatFloat(q.Bid1, 'f', -1, 64),
			"askPx":   strconv.FormatFloat(q.Ask1, 'f', -1, 64),
			"markPx":  strconv.FormatFloat(q.MarkPx, 'f', -1, 64),
			"open24h": strconv.FormatFloat(q.Open24h, 'f', -1, 64),
			"ts":      strconv.FormatInt(q.TsMs, 10),
		}
	}

	uid := m.accountUID()
	snap["schemaVersion"] = "v7.0"
	snap["asOf"] = effNowMs
	snap["writtenAtMs"] = effNowMs
	snap["seq"] = nextSeq
	snap["apiState"] = "HEALTHY"
	snap["mode"] = mode
	snap["accountUid"] = uid
	if bundle.BalanceRaw != nil || snap["balanceRaw"] == nil {
		snap["balanceRaw"] = normalizeBalanceRaw(bundle.BalanceRaw, acct.TotalEqUsd, acct.AvailUsdtUsd, effNowMs, effIso)
	}
	snap["swapPositions"] = swapPositions
	if snap["optionPositions"] == nil {
		snap["optionPositions"] = []any{}
	}
	snap["openOrders"] = openOrders
	snap["algoOrders"] = algoOrders
	if len(bundle.RecentFills) > 0 || snap["recentFills"] == nil {
		if bundle.RecentFills != nil {
			snap["recentFills"] = bundle.RecentFills
		} else {
			snap["recentFills"] = []any{}
		}
	}
	if snap["bills"] == nil {
		snap["bills"] = []any{}
	}
	if snap["positionsHistory"] == nil {
		snap["positionsHistory"] = []any{}
	}
	snap["tickersByInstId"] = tickersMap

	capSnap, _ := snap["capitalSnapshot"].(map[string]any)
	if capSnap == nil {
		capSnap = map[string]any{}
	}
	capSnap["schemaVersion"] = "v7.0"
	capSnap["accountUid"] = uid
	capSnap["asOf"] = effNowMs
	capSnap["asOfIso"] = effIso
	capSnap["totalEqUsd"] = acct.TotalEqUsd
	capSnap["usedMarginUsd"] = acct.UsedMarginUsd
	capSnap["perpTargetEqUsd"] = acct.TotalEqUsd * 0.80
	capSnap["unitNav"] = acct.UnitNav
	capSnap["peakUnitNav"] = acct.PeakUnitNav
	capSnap["ddPct"] = acct.TwrDdPct
	capSnap["units"] = units
	capSnap["availByCcy"] = map[string]any{
		"USDT": map[string]any{
			"availEq":      acct.AvailUsdtUsd,
			"spendableUsd": acct.AvailUsdtUsd,
		},
	}
	snap["capitalSnapshot"] = capSnap

	snap["liveRisk"] = map[string]any{
		"equity":                 acct.TotalEqUsd,
		"usedMarginUsd":          acct.UsedMarginUsd,
		"totalOpenRiskUsd":       totalOpenRiskUsd,
		"totalOpenRiskPct":       totalOpenRiskPct,
		"cryptoBetaLongRiskUsd":  cryptoBetaLongUsd,
		"cryptoBetaShortRiskUsd": cryptoBetaShortUsd,
		"cryptoBetaLongRiskPct":  cbLongPct,
		"cryptoBetaShortRiskPct": cbShortPct,
		"optionMarkedRiskUsd":    0,
		"slUnknown":              slUnknown,
		"dd20FlattenPaused":      acct.Dd20FlattenPaused,
		"slStreakPaused":         acct.SlStreakPaused,
		"consecutiveSl36h":       acct.ConsecutiveSl36h,
		"details":                riskDetails,
	}

	if err := writeJsonCompactAtomic(snapPath, snap); err != nil {
		return err
	}

	heartbeat := map[string]any{
		"schemaVersion":     "v7.0",
		"v9Version":         m.cfgVersion(),
		"ts":                effNowMs,
		"iso":               effIso,
		"mode":              mode,
		"apiState":          "HEALTHY",
		"daemonPid":         os.Getpid(),
		"totalEqUsd":        acct.TotalEqUsd,
		"availUsdtUsd":      acct.AvailUsdtUsd,
		"usedMarginUsd":     acct.UsedMarginUsd,
		"unitNav":           acct.UnitNav,
		"peakUnitNav":       acct.PeakUnitNav,
		"ddPct":             acct.TwrDdPct,
		"dd20FlattenPaused": acct.Dd20FlattenPaused,
		"slStreakPaused":    acct.SlStreakPaused,
		"consecutiveSl36h":  acct.ConsecutiveSl36h,
		"openPerps":         len(activePositions),
		"openOptions":       0,
		"llmTokensUsed":     0,
	}
	if err := writeJsonCompactAtomic(filepath.Join(legacyDir, "heartbeat.json"), heartbeat); err != nil {
		return err
	}

	if acct.TotalEqUsd > 0 && (m.lastEqHistoryMs == 0 || effNowMs-m.lastEqHistoryMs >= 60_000) {
		m.lastEqHistoryMs = effNowMs
		_ = appendJsonlLine(filepath.Join(legacyDir, "equity_history.jsonl"), map[string]any{
			"loggedAtMs":  effNowMs,
			"ts":          effNowMs,
			"iso":         effIso,
			"totalEqUsd":  acct.TotalEqUsd,
			"unitNav":     acct.UnitNav,
			"peakUnitNav": acct.PeakUnitNav,
			"ddPct":       acct.TwrDdPct,
			"mode":        mode,
		})
	}

	return nil
}

// RegisterOpenedPosition persists a newly opened position with immutable InitialRiskDistPx (P14 Fix),
// updates state/order_intents.json, and writes a complete factual Section 3.4 entry record to journal/trades.md.
func (m *Manager) RegisterOpenedPosition(pos contracts.TrackedPosition, clOrdId string, ordId string) error {
	m.mu.Lock()
	defer m.mu.Unlock()

	if strings.TrimSpace(pos.InstId) == "" {
		return errors.New("RegisterOpenedPosition: instId is required")
	}
	pos.InstId = strings.ToUpper(strings.TrimSpace(pos.InstId))
	pos.Side = strings.ToLower(strings.TrimSpace(pos.Side))
	if pos.Side != "long" && pos.Side != "short" {
		return fmt.Errorf("RegisterOpenedPosition: invalid side %q", pos.Side)
	}
	if pos.Contracts <= 0 {
		return fmt.Errorf("RegisterOpenedPosition: contracts must be > 0 (got %v)", pos.Contracts)
	}

	nowMs := time.Now().UTC().UnixMilli()
	nowIso := time.UnixMilli(nowMs).UTC().Format("2006-01-02T15:04:05.000Z")
	if pos.OpenedAtMs <= 0 {
		pos.OpenedAtMs = nowMs
	}
	if pos.MarkPx <= 0 {
		pos.MarkPx = pos.EntryPx
	}
	if pos.BestPx <= 0 {
		pos.BestPx = pos.EntryPx
	}
	if pos.WorstPx <= 0 {
		pos.WorstPx = pos.EntryPx
	}
	if pos.Profile == "" {
		pos.Profile = m.defaultProfile()
	} else {
		pos.Profile = strings.ToUpper(strings.TrimSpace(pos.Profile))
	}
	if pos.StallHoursLimit <= 0 {
		pos.StallHoursLimit = 16.0
	}
	if pos.Leverage <= 0 {
		pos.Leverage = 5
	}
	if pos.InitialRiskDistPx <= 0 {
		if pos.CurrentSlPx > 0 && math.Abs(pos.EntryPx-pos.CurrentSlPx) > 1e-8 {
			pos.InitialRiskDistPx = math.Abs(pos.EntryPx - pos.CurrentSlPx)
		} else {
			pos.InitialRiskDistPx = pos.EntryPx * 0.025
		}
	}
	if pos.StopDistPct <= 0 && pos.EntryPx > 0 {
		pos.StopDistPct = pos.InitialRiskDistPx / pos.EntryPx
	}

	activeGenomeId, activeGeneration := m.readActiveGenomeVersionLocked()
	if strings.TrimSpace(pos.GenomeId) == "" {
		pos.GenomeId = activeGenomeId
	}
	if pos.Generation == 0 {
		pos.Generation = activeGeneration
	}

	pos.SlAlgoId, pos.SlAlgoIds = normalizeSlAlgoIds(pos.SlAlgoId, pos.SlAlgoIds)
	if pos.SlCoveredContracts <= 0 && pos.CurrentSlPx > 0 && (pos.SlAlgoId != "" || len(pos.SlAlgoIds) > 0) {
		pos.SlCoveredContracts = pos.Contracts
	}

	spec := getInstSpec(pos.InstId)
	initRiskUsd := pos.Contracts * spec.CtVal * pos.InitialRiskDistPx
	if pos.MarginUsd <= 0 && pos.EntryPx > 0 && pos.Leverage > 0 {
		pos.MarginUsd = (pos.Contracts * spec.CtVal * pos.EntryPx) / float64(pos.Leverage)
	}

	meta := m.loadMetaLocked()
	if pos.EntryRiskPct <= 0 && meta.LastTotalEqUsd > 0 && initRiskUsd > 0 {
		pos.EntryRiskPct = initRiskUsd / meta.LastTotalEqUsd
	}

	reasonNote := strings.TrimSpace(pos.EntryReason)
	if reasonNote == "" {
		reasonNote = "autonomous signal entry"
	}
	pos.EntryReason = reasonNote

	positions, _ := m.loadPositionsLocked()
	replaced := false
	for i := range positions {
		if positions[i].InstId == pos.InstId {
			positions[i] = pos
			replaced = true
			break
		}
	}
	if !replaced {
		positions = append(positions, pos)
	}
	if err := m.savePositionsLocked(positions); err != nil {
		return err
	}

	meta.InitialContracts[pos.InstId] = pos.Contracts
	meta.UsedMarginUsd = sumPositionsMarginUsd(positions)
	delete(meta.ExitReasonByInst, pos.InstId)
	delete(meta.ExitOrdIdByInst, pos.InstId)
	if ordId != "" {
		meta.EntryOrdIdByInst[pos.InstId] = ordId
	}
	if clOrdId != "" {
		meta.EntryClOrdByInst[pos.InstId] = clOrdId
	}
	_ = m.saveMetaLocked(meta)

	thesesDoc := m.loadActiveThesesDocLocked()
	_ = m.syncActiveThesesLocked(thesesDoc, positions, 0, nowMs, nowIso)

	// Synchronize state/order_intents.json immediately upon fill.
	effClOrdId := strings.TrimSpace(clOrdId)
	if effClOrdId == "" {
		effClOrdId = fmt.Sprintf("v10o%d", nowMs)
	}
	okxOpenSide := "buy"
	if pos.Side == "short" {
		okxOpenSide = "sell"
	}
	_ = m.upsertOrderIntentLocked(OrderIntentRecord{
		ClOrdId:         effClOrdId,
		InstId:          pos.InstId,
		Sleeve:          "PERP",
		Side:            okxOpenSide,
		PosSide:         pos.Side,
		OrdType:         "limit",
		IntentClass:     "RISK_INCREASING",
		Action:          "OPEN_PERP",
		ReduceOnly:      false,
		Status:          "FILLED",
		TargetContracts: pos.Contracts,
		FilledContracts: pos.Contracts,
		FilledVwap:      pos.EntryPx,
		LimitTick:       pos.EntryPx,
		StopTick:        pos.CurrentSlPx,
		StopDistPx:      pos.InitialRiskDistPx,
		StopDistPct:     pos.StopDistPct,
		RiskPct:         pos.EntryRiskPct,
		Leverage:        pos.Leverage,
		MarginUsd:       pos.MarginUsd,
		MaxRiskUsd:      initRiskUsd,
		GenomeId:        pos.GenomeId,
		Generation:      pos.Generation,
		EntryReason:     reasonNote,
		ExchangeOrdId:   ordId,
		AlgoId:          pos.SlAlgoId,
		SlAlgoIds:       pos.SlAlgoIds,
		CreatedAtMs:     pos.OpenedAtMs,
		UpdatedAtMs:     nowMs,
		ReconciledAtMs:  nowMs,
	}, nowMs, nowIso)

	tpStr := "none"
	if pos.CurrentTpPx != nil && *pos.CurrentTpPx > 0 {
		tpStr = fmt.Sprintf("%.6g", *pos.CurrentTpPx)
	}
	algoListNote := "none"
	if len(pos.SlAlgoIds) > 0 {
		algoListNote = strings.Join(pos.SlAlgoIds, ",")
	}
	line := fmt.Sprintf(
		"\n## %s | OPEN | %s %s\n"+
			"- **开仓理由 (`entryReason`)**: %s\n"+
			"- **生效参数版本 (`genomeId`)**: `%s` (gen `%d`)\n"+
			"- **风险与杠杆 (`riskPct` / `leverage` / `stopDist`)**: riskPct=`%.2f%%` (`1R = $%.2f`), leverage=`%dx isolated` (margin=`$%.2f`), stopDistPx=`%.6g` (stopDistPct=`%.2f%%`).\n"+
			"- **委托与止损 (`Execution`)**: sz=`%.6g`, entry=`%.6g`, sl=`%.6g`, tp=`%s`, profile=`%s`, ordId=`%s`, clOrdId=`%s`, slAlgoIds=`%s`.\n",
		nowIso, pos.InstId, strings.ToUpper(pos.Side),
		reasonNote,
		pos.GenomeId, pos.Generation,
		pos.EntryRiskPct*100.0, initRiskUsd, pos.Leverage, pos.MarginUsd, pos.InitialRiskDistPx, pos.StopDistPct*100.0,
		pos.Contracts, pos.EntryPx, pos.CurrentSlPx, tpStr, pos.Profile, ordId, effClOrdId, algoListNote,
	)
	_ = appendTextFile(m.journalPath(), line)
	return nil
}

func isValidProfile(p string) bool {
	switch p {
	case "SWING_HYBRID", "RUNNER_PURE", "SCALP_TARGET", "AI_CUSTOM":
		return true
	default:
		return false
	}
}

// UpdatePositionProfile switches the exit profile / target TP / stall limit on a live tracked position.
func (m *Manager) UpdatePositionProfile(instId string, profile string, tpPx *float64, stallHours float64) error {
	m.mu.Lock()
	defer m.mu.Unlock()

	targetInst := strings.ToUpper(strings.TrimSpace(instId))
	prof := strings.ToUpper(strings.TrimSpace(profile))
	if !isValidProfile(prof) {
		return fmt.Errorf("invalid exit profile %q (expected SWING_HYBRID|RUNNER_PURE|SCALP_TARGET|AI_CUSTOM)", profile)
	}

	positions, err := m.loadPositionsLocked()
	if err != nil {
		return err
	}
	idx := -1
	for i := range positions {
		if positions[i].InstId == targetInst || positions[i].InstId == targetInst+"-USDT-SWAP" {
			idx = i
			break
		}
	}
	if idx < 0 {
		return fmt.Errorf("NO_OPEN_POSITION: %s", targetInst)
	}

	oldProf := positions[idx].Profile
	positions[idx].Profile = prof
	if tpPx != nil {
		if *tpPx <= 0 {
			positions[idx].CurrentTpPx = nil
		} else {
			v := *tpPx
			positions[idx].CurrentTpPx = &v
		}
	}
	if stallHours > 0 {
		positions[idx].StallHoursLimit = stallHours
	}
	if err := m.savePositionsLocked(positions); err != nil {
		return err
	}

	nowMs := time.Now().UTC().UnixMilli()
	nowIso := time.UnixMilli(nowMs).UTC().Format("2006-01-02T15:04:05.000Z")
	thesesDoc := m.loadActiveThesesDocLocked()
	_ = m.syncActiveThesesLocked(thesesDoc, positions, 0, nowMs, nowIso)

	tpNote := "unchanged"
	if tpPx != nil {
		if *tpPx <= 0 {
			tpNote = "none"
		} else {
			tpNote = fmt.Sprintf("%.6g", *tpPx)
		}
	}
	line := fmt.Sprintf(
		"\n- [%s] **PROFILE** `%s` %s `%s -> %s` tp=`%s` stallHours=`%.1f`\n",
		nowIso, positions[idx].InstId, strings.ToUpper(positions[idx].Side), oldProf, prof, tpNote, positions[idx].StallHoursLimit,
	)
	_ = appendTextFile(m.journalPath(), line)
	return nil
}

// UpdatePositionSl updates CurrentSlPx & single/comma-joined SlAlgoId while keeping InitialRiskDistPx strictly immutable (P14 Fix).
func (m *Manager) UpdatePositionSl(instId string, newSlPx float64, newAlgoId string, reason string) error {
	var ids []string
	if strings.TrimSpace(newAlgoId) != "" {
		ids = strings.Split(newAlgoId, ",")
	}
	return m.UpdatePositionSlMulti(instId, newSlPx, ids, reason)
}

// UpdatePositionSlMulti updates CurrentSlPx and ALL split-child SlAlgoIds synchronously while keeping InitialRiskDistPx immutable,
// updates order_intents.json, and appends a factual MOVE SL entry to journal/trades.md.
func (m *Manager) UpdatePositionSlMulti(instId string, newSlPx float64, newAlgoIds []string, reason string) error {
	m.mu.Lock()
	defer m.mu.Unlock()

	if newSlPx <= 0 {
		return fmt.Errorf("UpdatePositionSlMulti: newSlPx must be > 0 (got %v)", newSlPx)
	}
	targetInst := strings.ToUpper(strings.TrimSpace(instId))
	positions, err := m.loadPositionsLocked()
	if err != nil {
		return err
	}
	idx := -1
	for i := range positions {
		if positions[i].InstId == targetInst || positions[i].InstId == targetInst+"-USDT-SWAP" {
			idx = i
			break
		}
	}
	if idx < 0 {
		return fmt.Errorf("NO_OPEN_POSITION: %s", targetInst)
	}

	oldSl := positions[idx].CurrentSlPx
	positions[idx].CurrentSlPx = newSlPx
	primary, cleanIds := normalizeSlAlgoIds("", newAlgoIds)
	if len(cleanIds) > 0 {
		positions[idx].SlAlgoId = primary
		positions[idx].SlAlgoIds = cleanIds
	}
	positions[idx].SlCoveredContracts = positions[idx].Contracts

	if err := m.savePositionsLocked(positions); err != nil {
		return err
	}

	nowMs := time.Now().UTC().UnixMilli()
	nowIso := time.UnixMilli(nowMs).UTC().Format("2006-01-02T15:04:05.000Z")
	thesesDoc := m.loadActiveThesesDocLocked()
	_ = m.syncActiveThesesLocked(thesesDoc, positions, 0, nowMs, nowIso)

	// Keep active entry intent's stopTick & slAlgoIds in sync in state/order_intents.json.
	meta := m.loadMetaLocked()
	if entryClOrdId := meta.EntryClOrdByInst[positions[idx].InstId]; entryClOrdId != "" {
		doc := m.loadOrderIntentsDocLocked(nowIso)
		if intents, ok := doc["intents"].(map[string]any); ok {
			if prevIntent, ok := intents[entryClOrdId].(map[string]any); ok {
				prevIntent["stopTick"] = newSlPx
				prevIntent["algoId"] = positions[idx].SlAlgoId
				prevIntent["slAlgoIds"] = positions[idx].SlAlgoIds
				prevIntent["updatedAtMs"] = nowMs
				doc["updatedAt"] = nowIso
				_ = writeJsonAtomic(m.orderIntentsPath(), doc)
			}
		}
	}

	reasonClean := strings.TrimSpace(reason)
	if reasonClean == "" {
		reasonClean = "monotonic sl update"
	}
	algoListNote := positions[idx].SlAlgoId
	if len(positions[idx].SlAlgoIds) > 0 {
		algoListNote = strings.Join(positions[idx].SlAlgoIds, ",")
	}
	line := fmt.Sprintf(
		"\n- [%s] **MOVE SL** `%s` %s slAlgoIds=`%s` (count=`%d`) sl=`%.6g -> %.6g` initialRiskDistPx=`%.6g` (%s)\n",
		nowIso, positions[idx].InstId, strings.ToUpper(positions[idx].Side),
		algoListNote, len(positions[idx].SlAlgoIds), oldSl, newSlPx, positions[idx].InitialRiskDistPx, reasonClean,
	)
	_ = appendTextFile(m.journalPath(), line)
	return nil
}

// MarkPartialHarvestDone is disabled in V10 because Section 3.2 strictly prohibits midway partial position reductions.
func (m *Manager) MarkPartialHarvestDone(instId string, closedSz float64, reason string) error {
	return errors.New("PARTIAL_CLOSE_PROHIBITED_V10: Section 3.2 prohibits midway partial position reductions")
}

func (m *Manager) ensureWakeSeqLoadedLocked() {
	if m.wakeSeqLoaded {
		return
	}
	_, maxSeq, err := m.readWakeEventsSinceLocked(0)
	if err == nil {
		m.wakeSeq = maxSeq
	}
	m.wakeSeqLoaded = true
}

func (m *Manager) appendWakeEventsLocked(events []contracts.WakeEvent) error {
	if len(events) == 0 {
		return nil
	}
	m.ensureWakeSeqLoadedLocked()
	path := m.wakeQueuePath()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return fmt.Errorf("mkdir wake queue dir: %w", err)
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return fmt.Errorf("open wake queue %s: %w", path, err)
	}
	defer f.Close()

	nowMs := time.Now().UTC().UnixMilli()
	nowIso := time.UnixMilli(nowMs).UTC().Format("2006-01-02T15:04:05.000Z")
	wrote := false

	for i := range events {
		if events[i].Seq > 0 {
			if events[i].Seq > m.wakeSeq {
				m.wakeSeq = events[i].Seq
			}
			continue
		}
		m.wakeSeq++
		events[i].Seq = m.wakeSeq
		if events[i].TsMs <= 0 {
			events[i].TsMs = nowMs
		}
		if events[i].TsIso == "" {
			events[i].TsIso = nowIso
		}
		raw, err := json.Marshal(events[i])
		if err != nil {
			return fmt.Errorf("marshal wake event: %w", err)
		}
		raw = append(raw, '\n')
		if _, err := f.Write(raw); err != nil {
			return fmt.Errorf("write wake event: %w", err)
		}
		wrote = true
	}
	if wrote {
		return f.Sync()
	}
	return nil
}

// AppendWakeEvents assigns monotonic sequence numbers and appends events to state/v9/wake_events.jsonl.
func (m *Manager) AppendWakeEvents(events []contracts.WakeEvent) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.appendWakeEventsLocked(events)
}

func (m *Manager) readWakeEventsSinceLocked(seq int64) ([]contracts.WakeEvent, int64, error) {
	path := m.wakeQueuePath()
	f, err := os.Open(path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return []contracts.WakeEvent{}, seq, nil
		}
		return []contracts.WakeEvent{}, seq, err
	}
	defer f.Close()

	events := []contracts.WakeEvent{}
	var maxSeq int64
	if seq > 0 {
		maxSeq = seq
	}

	sc := bufio.NewScanner(f)
	sc.Buffer(make([]byte, 64*1024), 1024*1024)
	var lineIdx int64
	for sc.Scan() {
		lineIdx++
		line := bytes.TrimSpace(sc.Bytes())
		if len(line) == 0 {
			continue
		}
		var ev contracts.WakeEvent
		if err := json.Unmarshal(line, &ev); err != nil {
			continue
		}
		if ev.Seq <= 0 {
			ev.Seq = lineIdx
		}
		if ev.Seq > maxSeq {
			maxSeq = ev.Seq
		}
		if ev.Seq > seq {
			events = append(events, ev)
		}
	}
	if err := sc.Err(); err != nil {
		return events, maxSeq, err
	}
	return events, maxSeq, nil
}

// ReadWakeEventsSince returns all WakeEvents with Seq > seq and the highest sequence number observed.
func (m *Manager) ReadWakeEventsSince(seq int64) ([]contracts.WakeEvent, int64, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.readWakeEventsSinceLocked(seq)
}

func asString(v any) string {
	switch t := v.(type) {
	case nil:
		return ""
	case string:
		return strings.TrimSpace(t)
	case json.Number:
		return t.String()
	case float64:
		return strconv.FormatFloat(t, 'f', -1, 64)
	case int64:
		return strconv.FormatInt(t, 10)
	case int:
		return strconv.Itoa(t)
	case bool:
		if t {
			return "true"
		}
		return "false"
	default:
		return strings.TrimSpace(fmt.Sprintf("%v", t))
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
		f, err := t.Float64()
		if err != nil || math.IsNaN(f) || math.IsInf(f, 0) {
			return 0
		}
		return f
	case int64:
		return float64(t)
	case int:
		return float64(t)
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
		if math.IsNaN(t) || math.IsInf(t, 0) {
			return 0
		}
		return int64(t)
	case json.Number:
		if i, err := t.Int64(); err == nil {
			return i
		}
		if f, err := t.Float64(); err == nil && !math.IsNaN(f) && !math.IsInf(f, 0) {
			return int64(f)
		}
		return 0
	case string:
		s := strings.TrimSpace(t)
		if s == "" {
			return 0
		}
		if i, err := strconv.ParseInt(s, 10, 64); err == nil {
			return i
		}
		if f, err := strconv.ParseFloat(s, 64); err == nil && !math.IsNaN(f) && !math.IsInf(f, 0) {
			return int64(f)
		}
		return 0
	default:
		return 0
	}
}

func asBool(v any) bool {
	switch t := v.(type) {
	case bool:
		return t
	case string:
		s := strings.ToLower(strings.TrimSpace(t))
		return s == "true" || s == "1"
	case float64:
		return t != 0
	case int:
		return t != 0
	default:
		return false
	}
}
