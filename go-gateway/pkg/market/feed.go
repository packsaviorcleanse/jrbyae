// 📡 Trading signals: https://194-242-56-10.sslip.io/m/gh
package market

import (
	"bufio"
	"context"
	"crypto/rand"
	"crypto/sha1"
	"crypto/tls"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"aether-v9/pkg/contracts"
)

const (
	okxRestBaseURL        = "https://www.okx.com"
	okxPublicWsHost       = "ws.okx.com:8443"
	okxPublicWsServerName = "ws.okx.com"
	okxPublicWsPath       = "/ws/v5/public"
	fearGreedURL          = "https://api.alternative.me/fng/?limit=1"

	okxRequestTimeout = 8 * time.Second
	fngRequestTimeout = 4 * time.Second
	wsDialTimeout     = 6 * time.Second
	wsReadTimeout     = 25 * time.Second
	wsWriteTimeout    = 5 * time.Second
	wsPingInterval    = 15 * time.Second

	publicRatePerSec = 16.0
	publicBurst      = 8.0
	fundingBurst     = 12.0

	candleWorkerPoolSize = 12
	bookWorkerPoolSize   = 12
	maxHTTPBodyBytes     = 8 << 20
	maxWSFrameBytes      = 2 << 20

	wsMagicGUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
)

type tfSpec struct {
	bar      string
	periodMs uint32
}

var allTimeframes = []tfSpec{
	{bar: "15m", periodMs: 900_000},
	{bar: "1H", periodMs: 3_600_000},
	{bar: "4H", periodMs: 14_400_000},
}

var cryptoIntelBases = []string{"BTC", "ETH", "SOL", "DOGE"}

// ctValByInstId matches OKX linear USDT-margined SWAP contract sizes and rust-core/src/types.rs ACTIVE_SWAPS.
var ctValByInstId = map[string]float64{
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

var activeSwapSet = func() map[string]bool {
	m := make(map[string]bool, len(contracts.ActiveSwaps24))
	for _, id := range contracts.ActiveSwaps24 {
		m[id] = true
	}
	return m
}()

func instrumentCtVal(instId string) float64 {
	if v, ok := ctValByInstId[instId]; ok && v > 0 {
		return v
	}
	return 1.0
}

func normalizeSwapInstId(sym string) string {
	s := strings.TrimSpace(strings.ToUpper(sym))
	if s == "" {
		return ""
	}
	if activeSwapSet[s] {
		return s
	}
	candidate := s + "-USDT-SWAP"
	if activeSwapSet[candidate] {
		return candidate
	}
	return ""
}

// tokenBucket implements an O(1) reservation-based in-memory token bucket (zero spin, zero disk I/O).
type tokenBucket struct {
	mu         sync.Mutex
	ratePerSec float64
	burst      float64
	tokens     float64
	lastRefill time.Time
}

func newTokenBucket(ratePerSec, burst float64) *tokenBucket {
	return &tokenBucket{
		ratePerSec: ratePerSec,
		burst:      burst,
		tokens:     burst,
		lastRefill: time.Now(),
	}
}

func (b *tokenBucket) Wait(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}

	b.mu.Lock()
	now := time.Now()
	elapsed := now.Sub(b.lastRefill).Seconds()
	if elapsed > 0 {
		b.tokens = min(b.burst, b.tokens+elapsed*b.ratePerSec)
		b.lastRefill = now
	}
	if b.tokens >= 1.0 {
		b.tokens -= 1.0
		b.mu.Unlock()
		return nil
	}

	deficit := 1.0 - b.tokens
	waitDur := time.Duration(deficit / b.ratePerSec * float64(time.Second))
	if deadline, ok := ctx.Deadline(); ok && now.Add(waitDur).After(deadline) {
		b.mu.Unlock()
		return context.DeadlineExceeded
	}
	b.tokens -= 1.0
	b.mu.Unlock()

	timer := time.NewTimer(waitDur)
	defer timer.Stop()
	select {
	case <-timer.C:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

// Feed manages thread-safe live quotes, derivatives/macro intel, WebSocket streaming, and V9BARS01 binary candle storage.
type Feed struct {
	rootDir            string
	cfg                *contracts.V9Config
	barsDir            string
	liveMarketPath     string
	legacySnapshotPath string
	legacyIntelPath    string

	httpClient     *http.Client
	candlesLimiter *tokenBucket
	booksLimiter   *tokenBucket
	fundingLimiter *tokenBucket
	publicLimiter  *tokenBucket

	mu             sync.RWMutex
	updatedAtMs    int64
	quotes         map[string]contracts.LiveQuote
	intel          contracts.IntelSnapshot
	bars           map[string][]contracts.BarRecord // key: "<INST_ID>_<TF>"
	hydrated15m    map[string]bool
	last15mSyncMs  map[string]int64
	lastFundSyncMs map[string]int64

	candleSyncMu sync.Mutex
	persistMu    sync.Mutex
	lastWsBookMs atomic.Int64
	lastWsTickMs atomic.Int64
	bookRoundIdx atomic.Uint64
}

func resolvePath(rootDir, relOrAbs, fallbackRel string) string {
	p := strings.TrimSpace(relOrAbs)
	if p == "" {
		p = fallbackRel
	}
	if filepath.IsAbs(p) {
		return p
	}
	if rootDir == "" {
		return p
	}
	return filepath.Join(rootDir, p)
}

func defaultIntelSnapshot() contracts.IntelSnapshot {
	assets := make(map[string]contracts.AssetFlowIntel, len(cryptoIntelBases))
	for _, base := range cryptoIntelBases {
		assets[base] = contracts.AssetFlowIntel{
			Base:              base,
			SmartMoneyLongPct: -1,
			RetailLsRatio:     1.0,
			TopPosRatio:       1.0,
			OiDelta4hPct:      0.0,
			TakerBuy1hPct:     50.0,
			OptionsPcr:        0.0,
		}
	}
	return contracts.IntelSnapshot{
		GeneratedAtMs:          0,
		FearGreed:              50.0,
		Assets:                 assets,
		NextMacroBlackoutInMin: -1,
		NextMacroTitle:         "",
	}
}

// NewFeed initializes a proxy-aware HTTP/2 market feed with 16 req/s token-bucket rate limiters.
func NewFeed(rootDir string, cfg *contracts.V9Config) *Feed {
	var barsRel, liveMarketRel, legacyStateRel, memoryRel string
	if cfg != nil {
		barsRel = cfg.Paths.BarsDir
		liveMarketRel = cfg.Paths.LiveMarketPath
		legacyStateRel = cfg.Paths.LegacyStateDir
		memoryRel = cfg.Paths.MemoryDir
	}
	barsDir := resolvePath(rootDir, barsRel, "data/v9/bars")
	liveMarketPath := resolvePath(rootDir, liveMarketRel, "state/v9/live_market.json")
	legacyStateDir := resolvePath(rootDir, legacyStateRel, "state")
	memoryDir := resolvePath(rootDir, memoryRel, "memory")

	transport := &http.Transport{
		Proxy:                 http.ProxyFromEnvironment,
		MaxIdleConns:          64,
		MaxIdleConnsPerHost:   32,
		IdleConnTimeout:       90 * time.Second,
		TLSHandshakeTimeout:   5 * time.Second,
		ExpectContinueTimeout: 1 * time.Second,
		ResponseHeaderTimeout: 7 * time.Second,
		ForceAttemptHTTP2:     true,
	}

	return &Feed{
		rootDir:            rootDir,
		cfg:                cfg,
		barsDir:            barsDir,
		liveMarketPath:     liveMarketPath,
		legacySnapshotPath: filepath.Join(legacyStateDir, "live_snapshot.json"),
		legacyIntelPath:    filepath.Join(memoryDir, "intel_latest.json"),
		httpClient: &http.Client{
			Transport: transport,
		},
		candlesLimiter: newTokenBucket(publicRatePerSec, publicBurst),
		booksLimiter:   newTokenBucket(publicRatePerSec, publicBurst),
		fundingLimiter: newTokenBucket(publicRatePerSec, fundingBurst),
		publicLimiter:  newTokenBucket(publicRatePerSec, publicBurst),
		quotes:         make(map[string]contracts.LiveQuote, len(contracts.ActiveSwaps24)),
		intel:          defaultIntelSnapshot(),
		bars:           make(map[string][]contracts.BarRecord, len(contracts.ActiveSwaps24)*len(allTimeframes)),
		hydrated15m:    make(map[string]bool, len(contracts.ActiveSwaps24)),
		last15mSyncMs:  make(map[string]int64, len(contracts.ActiveSwaps24)),
		lastFundSyncMs: make(map[string]int64, len(contracts.ActiveSwaps24)),
	}
}

func barCacheKey(instId, bar string) string {
	return instId + "_" + bar
}

func (f *Feed) barFilePath(instId, bar string) string {
	return filepath.Join(f.barsDir, fmt.Sprintf("%s_%s.bin", instId, bar))
}

func parseStrFloat(s string) float64 {
	s = strings.TrimSpace(s)
	if s == "" {
		return 0
	}
	v, err := strconv.ParseFloat(s, 64)
	if err != nil || math.IsNaN(v) || math.IsInf(v, 0) {
		return 0
	}
	return v
}

func parseStrInt64(s string) int64 {
	s = strings.TrimSpace(s)
	if s == "" {
		return 0
	}
	if v, err := strconv.ParseInt(s, 10, 64); err == nil {
		return v
	}
	if vf, err := strconv.ParseFloat(s, 64); err == nil && !math.IsNaN(vf) && !math.IsInf(vf, 0) {
		return int64(vf)
	}
	return 0
}

// BootstrapFromDisk loads existing data/v9/bars/*.bin + state/v9/live_market.json,
// and seeds quotes/intel from legacy state/live_snapshot.json & memory/intel_latest.json if present.
func (f *Feed) BootstrapFromDisk() error {
	nowMs := time.Now().UnixMilli()

	// 1. Seed initial quotes from legacy state/live_snapshot.json if available.
	seededQuotes := make(map[string]contracts.LiveQuote, len(contracts.ActiveSwaps24))
	if snapBytes, err := os.ReadFile(f.legacySnapshotPath); err == nil && len(snapBytes) > 0 {
		var legacySnap struct {
			AsOf            int64 `json:"asOf"`
			TickersByInstId map[string]struct {
				InstId  string `json:"instId"`
				Last    string `json:"last"`
				AskPx   string `json:"askPx"`
				AskSz   string `json:"askSz"`
				BidPx   string `json:"bidPx"`
				BidSz   string `json:"bidSz"`
				Open24h string `json:"open24h"`
				Ts      string `json:"ts"`
			} `json:"tickersByInstId"`
		}
		if jerr := json.Unmarshal(snapBytes, &legacySnap); jerr == nil {
			for _, id := range contracts.ActiveSwaps24 {
				tk, ok := legacySnap.TickersByInstId[id]
				if !ok {
					continue
				}
				bid1 := parseStrFloat(tk.BidPx)
				ask1 := parseStrFloat(tk.AskPx)
				bidSz1 := parseStrFloat(tk.BidSz)
				askSz1 := parseStrFloat(tk.AskSz)
				lastPx := parseStrFloat(tk.Last)
				open24h := parseStrFloat(tk.Open24h)
				tsMs := parseStrInt64(tk.Ts)
				if tsMs <= 0 {
					tsMs = legacySnap.AsOf
				}
				markPx := lastPx
				if bid1 > 0 && ask1 > 0 {
					markPx = 0.5 * (bid1 + ask1)
				}
				ctVal := instrumentCtVal(id)
				if markPx > 0 || lastPx > 0 || bid1 > 0 {
					seededQuotes[id] = contracts.LiveQuote{
						InstId:       id,
						Bid1:         bid1,
						Ask1:         ask1,
						BidSz1:       bidSz1,
						AskSz1:       askSz1,
						Depth5BidUsd: bid1 * bidSz1 * ctVal,
						Depth5AskUsd: ask1 * askSz1 * ctVal,
						MarkPx:       markPx,
						LastPx:       lastPx,
						Open24h:      open24h,
						TsMs:         tsMs,
					}
				}
			}
		}
	}

	// 2. Seed intel fallback from memory/intel_latest.json if available.
	seededIntel := defaultIntelSnapshot()
	if legacyIntel, ok := f.loadLegacyIntelFallback(nowMs); ok {
		seededIntel = legacyIntel
	}

	// 3. Overlay state/v9/live_market.json if present and newer.
	var liveMarketUpdatedMs int64
	if lmBytes, err := os.ReadFile(f.liveMarketPath); err == nil && len(lmBytes) > 0 {
		var lm contracts.LiveMarketFile
		if jerr := json.Unmarshal(lmBytes, &lm); jerr == nil {
			liveMarketUpdatedMs = lm.UpdatedAtMs
			for id, q := range lm.Quotes {
				if !activeSwapSet[id] {
					continue
				}
				prev, exists := seededQuotes[id]
				if !exists || q.TsMs >= prev.TsMs || prev.LastPx <= 0 {
					if q.InstId == "" {
						q.InstId = id
					}
					seededQuotes[id] = q
				}
			}
			if lm.Intel.GeneratedAtMs >= seededIntel.GeneratedAtMs && len(lm.Intel.Assets) > 0 {
				mergedAssets := seededIntel.Assets
				if mergedAssets == nil {
					mergedAssets = make(map[string]contracts.AssetFlowIntel, len(cryptoIntelBases))
				}
				for k, v := range lm.Intel.Assets {
					if v.Base == "" {
						v.Base = k
					}
					mergedAssets[k] = v
				}
				lm.Intel.Assets = mergedAssets
				if lm.Intel.FearGreed <= 0 {
					lm.Intel.FearGreed = seededIntel.FearGreed
				}
				seededIntel = lm.Intel
			}
		}
	}

	// 4. Load existing data/v9/bars/<ID>_{15m,1H,4H}.bin files.
	loadedBars := make(map[string][]contracts.BarRecord, len(contracts.ActiveSwaps24)*len(allTimeframes))
	for _, id := range contracts.ActiveSwaps24 {
		for _, tf := range allTimeframes {
			p := f.barFilePath(id, tf.bar)
			_, recs, err := ReadBarsBin(p)
			if err != nil {
				continue
			}
			key := barCacheKey(id, tf.bar)
			loadedBars[key] = recs

			if len(recs) > 0 {
				last := recs[len(recs)-1]
				q := seededQuotes[id]
				if q.InstId == "" {
					q.InstId = id
				}
				if q.LastPx <= 0 && last.Close > 0 {
					q.LastPx = last.Close
				}
				if q.MarkPx <= 0 && last.Close > 0 {
					q.MarkPx = last.Close
				}
				if q.Bid1 <= 0 && last.Close > 0 {
					q.Bid1 = last.Close
				}
				if q.Ask1 <= 0 && last.Close > 0 {
					q.Ask1 = last.Close
				}
				if q.FundingRate == 0 && last.FundingRate != 0 {
					q.FundingRate = last.FundingRate
				}
				if q.TsMs <= 0 {
					q.TsMs = last.TsMs
				}
				seededQuotes[id] = q
			}
		}
	}

	f.mu.Lock()
	f.quotes = seededQuotes
	f.intel = seededIntel
	f.bars = loadedBars
	if liveMarketUpdatedMs > 0 {
		f.updatedAtMs = liveMarketUpdatedMs
	} else {
		f.updatedAtMs = nowMs
	}
	f.mu.Unlock()

	if _, err := os.Stat(f.liveMarketPath); errors.Is(err, os.ErrNotExist) {
		_ = f.persistLiveMarket()
	}
	return nil
}

// Snapshot returns a deep, thread-safe copy of current live quotes and intelligence.
func (f *Feed) Snapshot() contracts.LiveMarketFile {
	f.mu.RLock()
	defer f.mu.RUnlock()

	quotesCopy := make(map[string]contracts.LiveQuote, len(f.quotes))
	for k, v := range f.quotes {
		quotesCopy[k] = v
	}
	assetsCopy := make(map[string]contracts.AssetFlowIntel, len(f.intel.Assets))
	for k, v := range f.intel.Assets {
		assetsCopy[k] = v
	}

	intelCopy := f.intel
	intelCopy.Assets = assetsCopy

	upd := f.updatedAtMs
	if upd <= 0 {
		upd = time.Now().UnixMilli()
	}
	return contracts.LiveMarketFile{
		UpdatedAtMs: upd,
		Quotes:      quotesCopy,
		Intel:       intelCopy,
	}
}

func (f *Feed) persistLiveMarket() error {
	f.persistMu.Lock()
	defer f.persistMu.Unlock()

	snap := f.Snapshot()
	if snap.UpdatedAtMs <= 0 {
		snap.UpdatedAtMs = time.Now().UnixMilli()
	}
	raw, err := json.Marshal(snap)
	if err != nil {
		return err
	}
	return writeFileAtomic(f.liveMarketPath, raw, 0o644)
}

type okxEnvelope struct {
	Code string          `json:"code"`
	Msg  string          `json:"msg"`
	Data json.RawMessage `json:"data"`
}

// doOkxGet executes a GET against OKX REST with token-bucket pacing, strict 8s deadline, and 1 retry on 429/5xx.
func (f *Feed) doOkxGet(ctx context.Context, limiter *tokenBucket, pathWithQuery string, out any) error {
	fullURL := okxRestBaseURL + pathWithQuery
	var lastErr error

	for attempt := 0; attempt < 2; attempt++ {
		if attempt > 0 {
			timer := time.NewTimer(300 * time.Millisecond)
			select {
			case <-timer.C:
			case <-ctx.Done():
				timer.Stop()
				return ctx.Err()
			}
		}

		if limiter != nil {
			if err := limiter.Wait(ctx); err != nil {
				return err
			}
		}

		reqCtx, cancel := context.WithTimeout(ctx, okxRequestTimeout)
		req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, fullURL, nil)
		if err != nil {
			cancel()
			return err
		}
		req.Header.Set("Accept", "application/json")
		req.Header.Set("User-Agent", "aether-v9-gateway/9.0")

		resp, err := f.httpClient.Do(req)
		if err != nil {
			cancel()
			lastErr = err
			if ctx.Err() != nil {
				return ctx.Err()
			}
			continue
		}

		body, rerr := io.ReadAll(io.LimitReader(resp.Body, maxHTTPBodyBytes))
		_ = resp.Body.Close()
		cancel()

		if rerr != nil {
			lastErr = rerr
			continue
		}

		if resp.StatusCode == http.StatusTooManyRequests || resp.StatusCode >= 500 {
			lastErr = fmt.Errorf("okx %s http %d", pathWithQuery, resp.StatusCode)
			continue
		}
		if resp.StatusCode != http.StatusOK {
			return fmt.Errorf("okx %s http %d", pathWithQuery, resp.StatusCode)
		}

		var env okxEnvelope
		if err := json.Unmarshal(body, &env); err != nil {
			return fmt.Errorf("okx %s decode envelope: %w", pathWithQuery, err)
		}
		if env.Code == "50011" {
			lastErr = fmt.Errorf("okx %s rate limited (50011): %s", pathWithQuery, env.Msg)
			continue
		}
		if env.Code != "0" {
			return fmt.Errorf("okx %s error code=%s msg=%s", pathWithQuery, env.Code, env.Msg)
		}
		if out != nil && len(env.Data) > 0 {
			if err := json.Unmarshal(env.Data, out); err != nil {
				return fmt.Errorf("okx %s decode data: %w", pathWithQuery, err)
			}
		}
		return nil
	}

	if lastErr != nil {
		return lastErr
	}
	return fmt.Errorf("okx %s request failed", pathWithQuery)
}

func computeBookDepth5(instId string, bids, asks [][]string) (bid1, bidSz1, ask1, askSz1, depth5BidUsd, depth5AskUsd float64) {
	ctVal := instrumentCtVal(instId)
	for i := 0; i < len(bids) && i < 5; i++ {
		if len(bids[i]) < 2 {
			continue
		}
		px := parseStrFloat(bids[i][0])
		sz := parseStrFloat(bids[i][1])
		if px <= 0 || sz < 0 {
			continue
		}
		if i == 0 {
			bid1 = px
			bidSz1 = sz
		}
		depth5BidUsd += px * sz * ctVal
	}
	for i := 0; i < len(asks) && i < 5; i++ {
		if len(asks[i]) < 2 {
			continue
		}
		px := parseStrFloat(asks[i][0])
		sz := parseStrFloat(asks[i][1])
		if px <= 0 || sz < 0 {
			continue
		}
		if i == 0 {
			ask1 = px
			askSz1 = sz
		}
		depth5AskUsd += px * sz * ctVal
	}
	return
}

// syncBatchTickersAndMarks performs 2 batch calls covering all 24 ActiveSwaps24 in <150ms.
func (f *Feed) syncBatchTickersAndMarks(ctx context.Context) error {
	type tickerRow struct {
		InstId  string `json:"instId"`
		Last    string `json:"last"`
		AskPx   string `json:"askPx"`
		AskSz   string `json:"askSz"`
		BidPx   string `json:"bidPx"`
		BidSz   string `json:"bidSz"`
		Open24h string `json:"open24h"`
		Ts      string `json:"ts"`
	}
	type markRow struct {
		InstId string `json:"instId"`
		MarkPx string `json:"markPx"`
		Ts     string `json:"ts"`
	}

	var (
		tickers []tickerRow
		marks   []markRow
		errTick error
		errMark error
		wg      sync.WaitGroup
	)

	wg.Add(2)
	go func() {
		defer wg.Done()
		errTick = f.doOkxGet(ctx, f.publicLimiter, "/api/v5/market/tickers?instType=SWAP", &tickers)
	}()
	go func() {
		defer wg.Done()
		errMark = f.doOkxGet(ctx, f.publicLimiter, "/api/v5/public/mark-price?instType=SWAP", &marks)
	}()
	wg.Wait()

	if errTick != nil && errMark != nil {
		return fmt.Errorf("tickers & mark-price failed: %v; %v", errTick, errMark)
	}

	markByInst := make(map[string]markRow, len(contracts.ActiveSwaps24))
	for _, m := range marks {
		if activeSwapSet[m.InstId] {
			markByInst[m.InstId] = m
		}
	}

	nowMs := time.Now().UnixMilli()
	f.mu.Lock()
	for _, tk := range tickers {
		if !activeSwapSet[tk.InstId] {
			continue
		}
		q := f.quotes[tk.InstId]
		q.InstId = tk.InstId
		if v := parseStrFloat(tk.BidPx); v > 0 {
			q.Bid1 = v
		}
		if v := parseStrFloat(tk.BidSz); v >= 0 {
			q.BidSz1 = v
		}
		if v := parseStrFloat(tk.AskPx); v > 0 {
			q.Ask1 = v
		}
		if v := parseStrFloat(tk.AskSz); v >= 0 {
			q.AskSz1 = v
		}
		if v := parseStrFloat(tk.Last); v > 0 {
			q.LastPx = v
		}
		if v := parseStrFloat(tk.Open24h); v > 0 {
			q.Open24h = v
		}
		if ts := parseStrInt64(tk.Ts); ts > q.TsMs {
			q.TsMs = ts
		} else if q.TsMs <= 0 {
			q.TsMs = nowMs
		}

		ctVal := instrumentCtVal(tk.InstId)
		if q.Depth5BidUsd <= 0 && q.Bid1 > 0 && q.BidSz1 > 0 {
			q.Depth5BidUsd = q.Bid1 * q.BidSz1 * ctVal
		}
		if q.Depth5AskUsd <= 0 && q.Ask1 > 0 && q.AskSz1 > 0 {
			q.Depth5AskUsd = q.Ask1 * q.AskSz1 * ctVal
		}
		if q.MarkPx <= 0 {
			if q.Bid1 > 0 && q.Ask1 > 0 {
				q.MarkPx = 0.5 * (q.Bid1 + q.Ask1)
			} else if q.LastPx > 0 {
				q.MarkPx = q.LastPx
			}
		}
		f.quotes[tk.InstId] = q
	}

	for id, mr := range markByInst {
		mp := parseStrFloat(mr.MarkPx)
		if mp <= 0 {
			continue
		}
		q := f.quotes[id]
		q.InstId = id
		q.MarkPx = mp
		if q.LastPx <= 0 {
			q.LastPx = mp
		}
		if q.Bid1 <= 0 {
			q.Bid1 = mp
		}
		if q.Ask1 <= 0 {
			q.Ask1 = mp
		}
		if ts := parseStrInt64(mr.Ts); ts > q.TsMs {
			q.TsMs = ts
		}
		f.quotes[id] = q
	}
	f.updatedAtMs = nowMs
	f.mu.Unlock()

	return nil
}

func (f *Feed) syncBooksForSymbols(ctx context.Context, targets []string) error {
	if len(targets) == 0 {
		return nil
	}
	type bookPayload struct {
		Asks [][]string `json:"asks"`
		Bids [][]string `json:"bids"`
		Ts   string     `json:"ts"`
	}
	type bookResult struct {
		instId       string
		bid1         float64
		bidSz1       float64
		ask1         float64
		askSz1       float64
		depth5BidUsd float64
		depth5AskUsd float64
		tsMs         int64
		err          error
	}

	jobs := make(chan string, len(targets))
	for _, id := range targets {
		jobs <- id
	}
	close(jobs)

	results := make(chan bookResult, len(targets))
	workers := min(bookWorkerPoolSize, len(targets))
	var wg sync.WaitGroup
	wg.Add(workers)
	for w := 0; w < workers; w++ {
		go func() {
			defer wg.Done()
			for instId := range jobs {
				if ctx.Err() != nil {
					return
				}
				var rows []bookPayload
				endpoint := "/api/v5/market/books?instId=" + url.QueryEscape(instId) + "&sz=5"
				err := f.doOkxGet(ctx, f.booksLimiter, endpoint, &rows)
				if err != nil || len(rows) == 0 {
					if err == nil {
						err = errors.New("empty books data")
					}
					results <- bookResult{instId: instId, err: err}
					continue
				}
				b1, bs1, a1, as1, dBid, dAsk := computeBookDepth5(instId, rows[0].Bids, rows[0].Asks)
				results <- bookResult{
					instId:       instId,
					bid1:         b1,
					bidSz1:       bs1,
					ask1:         a1,
					askSz1:       as1,
					depth5BidUsd: dBid,
					depth5AskUsd: dAsk,
					tsMs:         parseStrInt64(rows[0].Ts),
				}
			}
		}()
	}
	wg.Wait()
	close(results)

	nowMs := time.Now().UnixMilli()
	var firstErr error
	var okCount int

	f.mu.Lock()
	for r := range results {
		if r.err != nil {
			if firstErr == nil {
				firstErr = r.err
			}
			continue
		}
		okCount++
		q := f.quotes[r.instId]
		q.InstId = r.instId
		if r.bid1 > 0 {
			q.Bid1 = r.bid1
			q.BidSz1 = r.bidSz1
		}
		if r.ask1 > 0 {
			q.Ask1 = r.ask1
			q.AskSz1 = r.askSz1
		}
		if r.depth5BidUsd > 0 {
			q.Depth5BidUsd = r.depth5BidUsd
		}
		if r.depth5AskUsd > 0 {
			q.Depth5AskUsd = r.depth5AskUsd
		}
		if q.MarkPx <= 0 && q.Bid1 > 0 && q.Ask1 > 0 {
			q.MarkPx = 0.5 * (q.Bid1 + q.Ask1)
		}
		if q.LastPx <= 0 && q.MarkPx > 0 {
			q.LastPx = q.MarkPx
		}
		if r.tsMs > q.TsMs {
			q.TsMs = r.tsMs
		} else if q.TsMs <= 0 {
			q.TsMs = nowMs
		}
		f.quotes[r.instId] = q
	}
	if okCount > 0 {
		f.updatedAtMs = nowMs
	}
	f.mu.Unlock()

	if okCount == 0 && firstErr != nil {
		return firstErr
	}
	return nil
}

// SyncTickersAndBooks fetches batch SWAP tickers + mark prices and concurrent top-5 L2 books
// for focusSymbols (or all 24 ActiveSwaps24 when focusSymbols is empty), then persists live_market.json.
func (f *Feed) SyncTickersAndBooks(ctx context.Context, focusSymbols []string) error {
	if err := f.syncBatchTickersAndMarks(ctx); err != nil {
		return err
	}

	var targets []string
	if len(focusSymbols) > 0 {
		seen := make(map[string]bool, len(focusSymbols))
		for _, raw := range focusSymbols {
			id := normalizeSwapInstId(raw)
			if id != "" && !seen[id] {
				seen[id] = true
				targets = append(targets, id)
			}
		}
	} else {
		targets = slices.Clone(contracts.ActiveSwaps24)
	}

	if len(targets) > 0 {
		_ = f.syncBooksForSymbols(ctx, targets)
	}
	return f.persistLiveMarket()
}

// SyncIncrementalCandles fetches incremental confirmed candles (15m/1H/4H) + funding rates + live OI
// across all 24 ActiveSwaps24 using a 12-goroutine worker pool, merging into data/v9/bars/<ID>_<TF>.bin.
func (f *Feed) SyncIncrementalCandles(ctx context.Context) (int, error) {
	f.candleSyncMu.Lock()
	defer f.candleSyncMu.Unlock()

	nowMs := time.Now().UnixMilli()

	// Kick off 1 batch open-interest request concurrently to attach live oiUsd to newly closed bars.
	type oiRow struct {
		InstId string `json:"instId"`
		Oi     string `json:"oi"`
		OiCcy  string `json:"oiCcy"`
		OiUsd  string `json:"oiUsd"`
	}
	oiUsdMap := make(map[string]float64, len(contracts.ActiveSwaps24))
	var oiMu sync.Mutex
	var oiWg sync.WaitGroup
	oiWg.Add(1)
	go func() {
		defer oiWg.Done()
		var rows []oiRow
		if err := f.doOkxGet(ctx, f.publicLimiter, "/api/v5/public/open-interest?instType=SWAP", &rows); err == nil {
			f.mu.RLock()
			defer f.mu.RUnlock()
			oiMu.Lock()
			defer oiMu.Unlock()
			for _, r := range rows {
				if !activeSwapSet[r.InstId] {
					continue
				}
				usd := parseStrFloat(r.OiUsd)
				if usd <= 0 {
					px := f.quotes[r.InstId].MarkPx
					if px <= 0 {
						px = f.quotes[r.InstId].LastPx
					}
					if oiCcy := parseStrFloat(r.OiCcy); oiCcy > 0 && px > 0 {
						usd = oiCcy * px
					} else if oi := parseStrFloat(r.Oi); oi > 0 && px > 0 {
						usd = oi * instrumentCtVal(r.InstId) * px
					}
				}
				if usd > 0 {
					oiUsdMap[r.InstId] = usd
				}
			}
		}
	}()

	type instSyncPlan struct {
		instId      string
		fetchTfs    []tfSpec
		needFunding bool
	}

	plans := make([]instSyncPlan, 0, len(contracts.ActiveSwaps24))
	for _, id := range contracts.ActiveSwaps24 {
		var tfsToFetch []tfSpec
		for _, tf := range allTimeframes {
			key := barCacheKey(id, tf.bar)
			f.mu.RLock()
			existing := f.bars[key]
			f.mu.RUnlock()

			if len(existing) == 0 {
				if _, recs, err := ReadBarsBin(f.barFilePath(id, tf.bar)); err == nil && len(recs) > 0 {
					existing = recs
					f.mu.Lock()
					f.bars[key] = recs
					f.mu.Unlock()
				}
			}

			period := int64(tf.periodMs)
			expectedLastClosedTs := (nowMs/period)*period - period
			var lastTs int64 = -1
			if len(existing) > 0 {
				lastTs = existing[len(existing)-1].TsMs
			}

			if tf.bar == "15m" {
				// Always refresh 15m so forming bar quote & real 15m OHLCV stay live in <1.2s.
				tfsToFetch = append(tfsToFetch, tf)
			} else if len(existing) == 0 || lastTs < expectedLastClosedTs {
				// 1H and 4H confirmed bars only change at :00 / 4H UTC boundaries (or when .bin is missing/behind).
				tfsToFetch = append(tfsToFetch, tf)
			}
		}

		f.mu.RLock()
		needFund := (nowMs-f.lastFundSyncMs[id] >= 45_000) || f.quotes[id].FundingRate == 0
		f.mu.RUnlock()

		plans = append(plans, instSyncPlan{
			instId:      id,
			fetchTfs:    tfsToFetch,
			needFunding: needFund,
		})
	}

	type rawFetchedTf struct {
		tf          tfSpec
		confirmed   []contracts.BarRecord
		formingLast float64
		formingTsMs int64
	}
	type instSyncResult struct {
		instId      string
		fundingRate float64
		hasFunding  bool
		tfs         []rawFetchedTf
		errs        []error
	}

	jobCh := make(chan instSyncPlan, len(plans))
	for _, p := range plans {
		jobCh <- p
	}
	close(jobCh)

	resCh := make(chan instSyncResult, len(plans))
	workers := min(candleWorkerPoolSize, len(plans))
	var wg sync.WaitGroup
	wg.Add(workers)

	for w := 0; w < workers; w++ {
		go func() {
			defer wg.Done()
			for plan := range jobCh {
				if ctx.Err() != nil {
					return
				}
				res := instSyncResult{instId: plan.instId}

				// 1. Fetch funding rate if needed.
				if plan.needFunding {
					var fundRows []struct {
						InstId      string `json:"instId"`
						FundingRate string `json:"fundingRate"`
					}
					ep := "/api/v5/public/funding-rate?instId=" + url.QueryEscape(plan.instId)
					if err := f.doOkxGet(ctx, f.fundingLimiter, ep, &fundRows); err == nil && len(fundRows) > 0 {
						res.fundingRate = parseStrFloat(fundRows[0].FundingRate)
						res.hasFunding = true
					}
				}

				// 2. Fetch required candle timeframes.
				for _, tf := range plan.fetchTfs {
					if ctx.Err() != nil {
						break
					}
					var rows [][]string
					ep := fmt.Sprintf("/api/v5/market/candles?instId=%s&bar=%s&limit=100",
						url.QueryEscape(plan.instId), url.QueryEscape(tf.bar))
					if err := f.doOkxGet(ctx, f.candlesLimiter, ep, &rows); err != nil {
						res.errs = append(res.errs, err)
						continue
					}

					fetched := rawFetchedTf{
						tf:        tf,
						confirmed: make([]contracts.BarRecord, 0, len(rows)),
					}
					callNowMs := time.Now().UnixMilli()
					for _, r := range rows {
						if len(r) < 6 {
							continue
						}
						ts := parseStrInt64(r[0])
						o := parseStrFloat(r[1])
						h := parseStrFloat(r[2])
						l := parseStrFloat(r[3])
						c := parseStrFloat(r[4])
						vol := parseStrFloat(r[5])
						if ts <= 0 || o <= 0 || h <= 0 || l <= 0 || c <= 0 || h < l {
							continue
						}
						confirmedFlag := true
						if len(r) >= 9 {
							confirmedFlag = strings.TrimSpace(r[8]) == "1"
						} else {
							confirmedFlag = ts+int64(tf.periodMs) <= callNowMs
						}

						if !confirmedFlag {
							if ts >= fetched.formingTsMs {
								fetched.formingTsMs = ts
								fetched.formingLast = c
							}
							continue
						}
						// Causal guard: never admit an unclosed bar into .bin storage.
						if ts+int64(tf.periodMs) > callNowMs+5_000 {
							continue
						}
						fetched.confirmed = append(fetched.confirmed, contracts.BarRecord{
							TsMs:  ts,
							Open:  o,
							High:  h,
							Low:   l,
							Close: c,
							Vol:   vol,
						})
					}
					res.tfs = append(res.tfs, fetched)
				}

				resCh <- res
			}
		}()
	}

	wg.Wait()
	oiWg.Wait()
	close(resCh)

	var (
		updatedSeries int
		firstErr      error
	)

	for res := range resCh {
		for _, e := range res.errs {
			if firstErr == nil {
				firstErr = e
			}
		}

		oiMu.Lock()
		liveOiUsd := oiUsdMap[res.instId]
		oiMu.Unlock()

		f.mu.Lock()
		q := f.quotes[res.instId]
		q.InstId = res.instId
		if res.hasFunding {
			q.FundingRate = res.fundingRate
			f.lastFundSyncMs[res.instId] = nowMs
		}
		liveFunding := q.FundingRate
		f.mu.Unlock()

		var newestFormingPx float64
		var newestFormingTs int64

		for _, item := range res.tfs {
			if item.formingLast > 0 && item.formingTsMs >= newestFormingTs {
				newestFormingTs = item.formingTsMs
				newestFormingPx = item.formingLast
			}
			if len(item.confirmed) == 0 {
				continue
			}

			// Attach live oiUsd & fundingRate onto the newest closed bar (within 2 periods of nowMs).
			period := int64(item.tf.periodMs)
			for i := range item.confirmed {
				if nowMs-item.confirmed[i].TsMs <= 2*period {
					if item.confirmed[i].OiUsd == 0 && liveOiUsd > 0 {
						item.confirmed[i].OiUsd = liveOiUsd
					}
					if item.confirmed[i].FundingRate == 0 && liveFunding != 0 {
						item.confirmed[i].FundingRate = liveFunding
					}
				}
			}

			key := barCacheKey(res.instId, item.tf.bar)
			f.mu.RLock()
			existing := f.bars[key]
			f.mu.RUnlock()

			combined := make([]contracts.BarRecord, 0, len(existing)+len(item.confirmed))
			combined = append(combined, existing...)
			combined = append(combined, item.confirmed...)
			merged := normalizeAndDedupBars(combined)

			binPath := f.barFilePath(res.instId, item.tf.bar)
			if err := WriteBarsBinAtomic(binPath, item.tf.periodMs, merged); err != nil {
				if firstErr == nil {
					firstErr = err
				}
				continue
			}

			f.mu.Lock()
			f.bars[key] = merged
			if item.tf.bar == "15m" {
				f.hydrated15m[res.instId] = true
				f.last15mSyncMs[res.instId] = nowMs
			}
			f.mu.Unlock()
			updatedSeries++
		}

		// Update live quote from forming bar if live ticker is older or uninitialized.
		if newestFormingPx > 0 || res.hasFunding {
			f.mu.Lock()
			q := f.quotes[res.instId]
			q.InstId = res.instId
			if res.hasFunding {
				q.FundingRate = res.fundingRate
			}
			if newestFormingPx > 0 {
				if q.LastPx <= 0 || q.TsMs < newestFormingTs {
					q.LastPx = newestFormingPx
				}
				if q.MarkPx <= 0 {
					q.MarkPx = newestFormingPx
				}
				if q.Bid1 <= 0 {
					q.Bid1 = newestFormingPx
				}
				if q.Ask1 <= 0 {
					q.Ask1 = newestFormingPx
				}
				if q.TsMs <= 0 {
					q.TsMs = nowMs
				}
			}
			f.quotes[res.instId] = q
			f.updatedAtMs = nowMs
			f.mu.Unlock()
		}
	}

	_ = f.persistLiveMarket()

	if ctx.Err() != nil {
		return updatedSeries, ctx.Err()
	}
	if updatedSeries == 0 && firstErr != nil {
		return 0, firstErr
	}
	return updatedSeries, nil
}

func isTier1MacroTitle(title string) bool {
	u := strings.ToUpper(title)
	keywords := []string{
		"CPI", "INFLATION RATE", "NON FARM", "NON-FARM", "PAYROLL",
		"INTEREST RATE DECISION", "FOMC", "PCE PRICE", "GDP",
	}
	for _, kw := range keywords {
		if strings.Contains(u, kw) {
			return true
		}
	}
	return false
}

// loadLegacyIntelFallback parses memory/intel_latest.json to guarantee cold-boot & offline resilience.
func (f *Feed) loadLegacyIntelFallback(nowMs int64) (contracts.IntelSnapshot, bool) {
	snap := defaultIntelSnapshot()
	raw, err := os.ReadFile(f.legacyIntelPath)
	if err != nil || len(raw) == 0 {
		return snap, false
	}

	var doc struct {
		GeneratedAt string `json:"generatedAt"`
		FearGreed   *struct {
			Value float64 `json:"value"`
		} `json:"fearGreed"`
		AssetBias map[string]struct {
			SmartMoneyLongPct *float64 `json:"smartMoneyLongPct"`
			RetailLsRatio     *float64 `json:"retailLsRatio"`
			TopTraderPosLs4h  *float64 `json:"topTraderPosLs4h"`
			OiChg4hPct        *float64 `json:"oiChg4hPct"`
			TakerBuyPct1h     *float64 `json:"takerBuyPct1h"`
			OptOiPcr          *float64 `json:"optOiPcr"`
		} `json:"assetBias"`
		SmartMoney []struct {
			Ccy               string  `json:"ccy"`
			WeightedLongRatio float64 `json:"weightedLongRatio"`
		} `json:"smartMoney"`
		Rubik []struct {
			Ccy                  string   `json:"ccy"`
			RetailLongShortRatio *float64 `json:"retailLongShortRatio"`
			TopTraderPosLs4h     *float64 `json:"topTraderPosLs4h"`
			OiChg4hPct           *float64 `json:"oiChg4hPct"`
			TakerBuyRatio1h      *float64 `json:"takerBuyRatio1h"`
			OptOiPutCallRatio    *float64 `json:"optOiPutCallRatio"`
		} `json:"rubik"`
		UpcomingMacro []struct {
			Region  string `json:"region"`
			Event   string `json:"event"`
			DateIso string `json:"dateIso"`
		} `json:"upcomingMacro"`
	}

	if err := json.Unmarshal(raw, &doc); err != nil {
		return snap, false
	}

	if t, err := time.Parse(time.RFC3339Nano, doc.GeneratedAt); err == nil {
		snap.GeneratedAtMs = t.UnixMilli()
	} else {
		snap.GeneratedAtMs = nowMs
	}
	if doc.FearGreed != nil && doc.FearGreed.Value > 0 && doc.FearGreed.Value <= 100 {
		snap.FearGreed = doc.FearGreed.Value
	}

	for _, base := range cryptoIntelBases {
		af := snap.Assets[base]
		af.Base = base
		if ab, ok := doc.AssetBias[base]; ok {
			if ab.SmartMoneyLongPct != nil && !math.IsNaN(*ab.SmartMoneyLongPct) {
				af.SmartMoneyLongPct = *ab.SmartMoneyLongPct
			}
			if ab.RetailLsRatio != nil && *ab.RetailLsRatio > 0 {
				af.RetailLsRatio = *ab.RetailLsRatio
			}
			if ab.TopTraderPosLs4h != nil && *ab.TopTraderPosLs4h > 0 {
				af.TopPosRatio = *ab.TopTraderPosLs4h
			}
			if ab.OiChg4hPct != nil && !math.IsNaN(*ab.OiChg4hPct) {
				af.OiDelta4hPct = *ab.OiChg4hPct
			}
			if ab.TakerBuyPct1h != nil && *ab.TakerBuyPct1h > 0 {
				af.TakerBuy1hPct = *ab.TakerBuyPct1h
			}
			if ab.OptOiPcr != nil && *ab.OptOiPcr > 0 {
				af.OptionsPcr = *ab.OptOiPcr
			}
		}
		for _, sm := range doc.SmartMoney {
			if strings.EqualFold(sm.Ccy, base) && af.SmartMoneyLongPct < 0 && sm.WeightedLongRatio >= 0 {
				af.SmartMoneyLongPct = sm.WeightedLongRatio * 100.0
			}
		}
		for _, rk := range doc.Rubik {
			if !strings.EqualFold(rk.Ccy, base) {
				continue
			}
			if rk.RetailLongShortRatio != nil && *rk.RetailLongShortRatio > 0 {
				af.RetailLsRatio = *rk.RetailLongShortRatio
			}
			if rk.TopTraderPosLs4h != nil && *rk.TopTraderPosLs4h > 0 {
				af.TopPosRatio = *rk.TopTraderPosLs4h
			}
			if rk.OiChg4hPct != nil && !math.IsNaN(*rk.OiChg4hPct) {
				af.OiDelta4hPct = *rk.OiChg4hPct
			}
			if rk.TakerBuyRatio1h != nil && *rk.TakerBuyRatio1h > 0 {
				af.TakerBuy1hPct = *rk.TakerBuyRatio1h * 100.0
			}
			if rk.OptOiPutCallRatio != nil && *rk.OptOiPutCallRatio > 0 {
				af.OptionsPcr = *rk.OptOiPutCallRatio
			}
		}
		if af.SmartMoneyLongPct < 0 && af.TopPosRatio > 0 {
			af.SmartMoneyLongPct = (af.TopPosRatio / (1.0 + af.TopPosRatio)) * 100.0
		}
		snap.Assets[base] = af
	}

	var bestDiffMin int64 = math.MaxInt64
	var bestTitle string
	for _, ev := range doc.UpcomingMacro {
		if !strings.EqualFold(strings.TrimSpace(ev.Region), "United States") || !isTier1MacroTitle(ev.Event) {
			continue
		}
		t, err := time.Parse(time.RFC3339Nano, ev.DateIso)
		if err != nil {
			continue
		}
		diffMin := (t.UnixMilli() - nowMs) / 60_000
		if diffMin >= -25 && diffMin <= 24*60 {
			if bestTitle == "" || diffMin < bestDiffMin {
				bestDiffMin = diffMin
				bestTitle = ev.Event
			}
		}
	}
	if bestTitle != "" {
		snap.NextMacroBlackoutInMin = bestDiffMin
		snap.NextMacroTitle = bestTitle
	}

	return snap, true
}

func (f *Feed) fetchFearGreedLive(ctx context.Context) (float64, error) {
	reqCtx, cancel := context.WithTimeout(ctx, fngRequestTimeout)
	defer cancel()

	req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, fearGreedURL, nil)
	if err != nil {
		return 0, err
	}
	req.Header.Set("Accept", "application/json")
	req.Header.Set("User-Agent", "aether-v9-gateway/9.0")

	resp, err := f.httpClient.Do(req)
	if err != nil {
		return 0, err
	}
	body, rerr := io.ReadAll(io.LimitReader(resp.Body, 256*1024))
	_ = resp.Body.Close()
	if rerr != nil {
		return 0, rerr
	}
	if resp.StatusCode != http.StatusOK {
		return 0, fmt.Errorf("fng http %d", resp.StatusCode)
	}

	var payload struct {
		Data []struct {
			Value string `json:"value"`
		} `json:"data"`
	}
	if err := json.Unmarshal(body, &payload); err != nil {
		return 0, err
	}
	if len(payload.Data) == 0 {
		return 0, errors.New("empty fng data")
	}
	val := parseStrFloat(payload.Data[0].Value)
	if val <= 0 || val > 100 {
		return 0, fmt.Errorf("invalid fng value %q", payload.Data[0].Value)
	}
	return val, nil
}

func computeOiDelta4hPct(rows [][]string, nowMs int64) (float64, bool) {
	type pt struct {
		ts int64
		oi float64
	}
	if len(rows) < 2 {
		return 0, false
	}
	closed := make([]pt, 0, len(rows))
	all := make([]pt, 0, len(rows))
	for _, r := range rows {
		if len(r) < 2 {
			continue
		}
		ts := parseStrInt64(r[0])
		oi := parseStrFloat(r[1])
		if ts <= 0 || oi <= 0 {
			continue
		}
		all = append(all, pt{ts: ts, oi: oi})
		if ts+4*3_600_000 <= nowMs {
			closed = append(closed, pt{ts: ts, oi: oi})
		}
	}
	pick := closed
	if len(pick) < 2 {
		pick = all
	}
	if len(pick) < 2 {
		return 0, false
	}
	slices.SortFunc(pick, func(a, b pt) int {
		if a.ts < b.ts {
			return -1
		}
		if a.ts > b.ts {
			return 1
		}
		return 0
	})
	cur := pick[len(pick)-1]
	prev := pick[len(pick)-2]
	if prev.oi <= 0 {
		return 0, false
	}
	return ((cur.oi - prev.oi) / prev.oi) * 100.0, true
}

// SyncIntel fetches live Fear & Greed (4s timeout) + OKX Rubik derivatives ratios/OI/taker flow
// across BTC/ETH/SOL/DOGE with automatic fallback to memory/intel_latest.json, then persists live_market.json.
func (f *Feed) SyncIntel(ctx context.Context) error {
	nowMs := time.Now().UnixMilli()

	// Start from existing in-memory intel overlaid with memory/intel_latest.json fallback.
	f.mu.RLock()
	baseSnap := f.intel
	prevAssets := make(map[string]contracts.AssetFlowIntel, len(cryptoIntelBases))
	for k, v := range f.intel.Assets {
		prevAssets[k] = v
	}
	f.mu.RUnlock()

	if fallbackSnap, ok := f.loadLegacyIntelFallback(nowMs); ok {
		if baseSnap.FearGreed <= 0 || baseSnap.GeneratedAtMs == 0 {
			baseSnap.FearGreed = fallbackSnap.FearGreed
		}
		baseSnap.NextMacroBlackoutInMin = fallbackSnap.NextMacroBlackoutInMin
		baseSnap.NextMacroTitle = fallbackSnap.NextMacroTitle
		for _, ccy := range cryptoIntelBases {
			fb := fallbackSnap.Assets[ccy]
			cur, hasCur := prevAssets[ccy]
			if !hasCur || baseSnap.GeneratedAtMs == 0 {
				prevAssets[ccy] = fb
				continue
			}
			// Keep real Top-100 SmartMoneyLongPct from intel_latest.json when present.
			if fb.SmartMoneyLongPct >= 0 {
				cur.SmartMoneyLongPct = fb.SmartMoneyLongPct
			}
			if cur.RetailLsRatio <= 0 && fb.RetailLsRatio > 0 {
				cur.RetailLsRatio = fb.RetailLsRatio
			}
			if cur.TopPosRatio <= 0 && fb.TopPosRatio > 0 {
				cur.TopPosRatio = fb.TopPosRatio
			}
			if cur.TakerBuy1hPct <= 0 && fb.TakerBuy1hPct > 0 {
				cur.TakerBuy1hPct = fb.TakerBuy1hPct
			}
			if cur.OptionsPcr <= 0 && fb.OptionsPcr > 0 {
				cur.OptionsPcr = fb.OptionsPcr
			}
			prevAssets[ccy] = cur
		}
	}
	for _, ccy := range cryptoIntelBases {
		if _, ok := prevAssets[ccy]; !ok {
			prevAssets[ccy] = defaultIntelSnapshot().Assets[ccy]
		}
	}

	var (
		liveFng    float64
		hasLiveFng bool
		wg         sync.WaitGroup
		assetMu    sync.Mutex
	)

	wg.Add(1)
	go func() {
		defer wg.Done()
		if v, err := f.fetchFearGreedLive(ctx); err == nil && v > 0 {
			liveFng = v
			hasLiveFng = true
		}
	}()

	for _, base := range cryptoIntelBases {
		ccy := base
		instId := ccy + "-USDT-SWAP"
		wg.Add(1)
		go func() {
			defer wg.Done()

			var (
				lsRows     [][]string
				topPosRows [][]string
				oiRows     [][]string
				takerRows  [][]string
				pcrRows    [][]string
				subWg      sync.WaitGroup
			)

			subWg.Add(4)
			go func() {
				defer subWg.Done()
				ep := "/api/v5/rubik/stat/contracts/long-short-account-ratio-contract?instId=" + url.QueryEscape(instId) + "&period=1H&limit=2"
				_ = f.doOkxGet(ctx, f.publicLimiter, ep, &lsRows)
			}()
			go func() {
				defer subWg.Done()
				ep := "/api/v5/rubik/stat/contracts/long-short-position-ratio-contract-top-trader?instId=" + url.QueryEscape(instId) + "&period=4H&limit=2"
				_ = f.doOkxGet(ctx, f.publicLimiter, ep, &topPosRows)
			}()
			go func() {
				defer subWg.Done()
				ep := "/api/v5/rubik/stat/contracts/open-interest-history?instId=" + url.QueryEscape(instId) + "&period=4H&limit=4"
				_ = f.doOkxGet(ctx, f.publicLimiter, ep, &oiRows)
			}()
			go func() {
				defer subWg.Done()
				ep := "/api/v5/rubik/stat/taker-volume-contract?instId=" + url.QueryEscape(instId) + "&period=1H&limit=2"
				_ = f.doOkxGet(ctx, f.publicLimiter, ep, &takerRows)
			}()

			if ccy == "BTC" || ccy == "ETH" {
				subWg.Add(1)
				go func() {
					defer subWg.Done()
					ep := "/api/v5/rubik/stat/option/open-interest-volume-ratio?ccy=" + url.QueryEscape(ccy) + "&period=8H"
					_ = f.doOkxGet(ctx, f.publicLimiter, ep, &pcrRows)
				}()
			}

			subWg.Wait()

			assetMu.Lock()
			af := prevAssets[ccy]
			af.Base = ccy

			if len(lsRows) > 0 && len(lsRows[0]) >= 2 {
				if v := parseStrFloat(lsRows[0][1]); v > 0 {
					af.RetailLsRatio = v
				}
			}
			if len(topPosRows) > 0 && len(topPosRows[0]) >= 2 {
				if v := parseStrFloat(topPosRows[0][1]); v > 0 {
					af.TopPosRatio = v
					if af.SmartMoneyLongPct < 0 {
						af.SmartMoneyLongPct = (v / (1.0 + v)) * 100.0
					}
				}
			}
			if deltaPct, ok := computeOiDelta4hPct(oiRows, nowMs); ok {
				af.OiDelta4hPct = deltaPct
			}
			if len(takerRows) > 0 && len(takerRows[0]) >= 3 {
				sellVol := parseStrFloat(takerRows[0][1])
				buyVol := parseStrFloat(takerRows[0][2])
				if tot := sellVol + buyVol; tot > 0 {
					af.TakerBuy1hPct = (buyVol / tot) * 100.0
				}
			}
			if len(pcrRows) > 0 && len(pcrRows[0]) >= 2 {
				if v := parseStrFloat(pcrRows[0][1]); v > 0 {
					af.OptionsPcr = v
				}
			}
			if af.SmartMoneyLongPct < 0 {
				if af.TopPosRatio > 0 {
					af.SmartMoneyLongPct = (af.TopPosRatio / (1.0 + af.TopPosRatio)) * 100.0
				} else {
					af.SmartMoneyLongPct = 50.0
				}
			}
			prevAssets[ccy] = af
			assetMu.Unlock()
		}()
	}

	wg.Wait()

	if hasLiveFng {
		baseSnap.FearGreed = liveFng
	} else if baseSnap.FearGreed <= 0 {
		baseSnap.FearGreed = 50.0
	}
	baseSnap.GeneratedAtMs = nowMs
	baseSnap.Assets = prevAssets

	f.mu.Lock()
	f.intel = baseSnap
	f.updatedAtMs = nowMs
	f.mu.Unlock()

	return f.persistLiveMarket()
}

// ============================================================================
// Pure Go stdlib TLS + HTTP CONNECT Proxy RFC-6455 WebSocket Client
// ============================================================================

type bufferedConn struct {
	net.Conn
	r io.Reader
}

func (bc *bufferedConn) Read(p []byte) (int, error) {
	return bc.r.Read(p)
}

type wsClient struct {
	conn    net.Conn
	br      *bufio.Reader
	writeMu sync.Mutex
}

func dialOkxPublicWS(ctx context.Context) (*wsClient, error) {
	dialCtx, cancel := context.WithTimeout(ctx, wsDialTimeout)
	defer cancel()

	targetReq := &http.Request{
		Method: http.MethodGet,
		URL: &url.URL{
			Scheme: "https",
			Host:   okxPublicWsHost,
			Path:   okxPublicWsPath,
		},
	}
	proxyURL, err := http.ProxyFromEnvironment(targetReq)
	if err != nil {
		return nil, fmt.Errorf("resolve proxy: %w", err)
	}

	dialer := &net.Dialer{
		Timeout:   wsDialTimeout,
		KeepAlive: 30 * time.Second,
	}

	var rawConn net.Conn
	if proxyURL != nil && proxyURL.Host != "" {
		proxyAddr := proxyURL.Host
		if _, _, splitErr := net.SplitHostPort(proxyAddr); splitErr != nil {
			if strings.EqualFold(proxyURL.Scheme, "https") {
				proxyAddr = net.JoinHostPort(proxyAddr, "443")
			} else {
				proxyAddr = net.JoinHostPort(proxyAddr, "80")
			}
		}

		pConn, derr := dialer.DialContext(dialCtx, "tcp", proxyAddr)
		if derr != nil {
			return nil, fmt.Errorf("dial proxy %s: %w", proxyAddr, derr)
		}
		if strings.EqualFold(proxyURL.Scheme, "https") {
			pHost, _, _ := net.SplitHostPort(proxyAddr)
			tlsProxy := tls.Client(pConn, &tls.Config{
				ServerName: pHost,
				MinVersion: tls.VersionTLS12,
			})
			if herr := tlsProxy.HandshakeContext(dialCtx); herr != nil {
				_ = pConn.Close()
				return nil, fmt.Errorf("proxy tls handshake: %w", herr)
			}
			pConn = tlsProxy
		}

		_ = pConn.SetDeadline(time.Now().Add(wsDialTimeout))
		var connectBuf strings.Builder
		connectBuf.WriteString("CONNECT " + okxPublicWsHost + " HTTP/1.1\r\n")
		connectBuf.WriteString("Host: " + okxPublicWsHost + "\r\n")
		connectBuf.WriteString("User-Agent: aether-v9-gateway/9.0\r\n")
		if proxyURL.User != nil {
			pass, _ := proxyURL.User.Password()
			creds := base64.StdEncoding.EncodeToString([]byte(proxyURL.User.Username() + ":" + pass))
			connectBuf.WriteString("Proxy-Authorization: Basic " + creds + "\r\n")
		}
		connectBuf.WriteString("\r\n")

		if _, werr := io.WriteString(pConn, connectBuf.String()); werr != nil {
			_ = pConn.Close()
			return nil, fmt.Errorf("proxy CONNECT write: %w", werr)
		}

		pReader := bufio.NewReader(pConn)
		connectResp, rerr := http.ReadResponse(pReader, &http.Request{Method: http.MethodConnect})
		if rerr != nil {
			_ = pConn.Close()
			return nil, fmt.Errorf("proxy CONNECT read: %w", rerr)
		}
		_ = connectResp.Body.Close()
		if connectResp.StatusCode != http.StatusOK {
			_ = pConn.Close()
			return nil, fmt.Errorf("proxy CONNECT rejected: %s", connectResp.Status)
		}
		if buffered := pReader.Buffered(); buffered > 0 {
			rawConn = &bufferedConn{
				Conn: pConn,
				r:    io.MultiReader(io.LimitReader(pReader, int64(buffered)), pConn),
			}
		} else {
			rawConn = pConn
		}
	} else {
		c, derr := dialer.DialContext(dialCtx, "tcp", okxPublicWsHost)
		if derr != nil {
			return nil, fmt.Errorf("dial %s: %w", okxPublicWsHost, derr)
		}
		rawConn = c
	}

	tlsConn := tls.Client(rawConn, &tls.Config{
		ServerName: okxPublicWsServerName,
		MinVersion: tls.VersionTLS12,
		NextProtos: []string{"http/1.1"},
	})
	if err := tlsConn.HandshakeContext(dialCtx); err != nil {
		_ = rawConn.Close()
		return nil, fmt.Errorf("ws tls handshake: %w", err)
	}

	var keyBytes [16]byte
	if _, err := io.ReadFull(rand.Reader, keyBytes[:]); err != nil {
		_ = tlsConn.Close()
		return nil, err
	}
	secKey := base64.StdEncoding.EncodeToString(keyBytes[:])
	acceptSum := sha1.Sum([]byte(secKey + wsMagicGUID))
	expectedAccept := base64.StdEncoding.EncodeToString(acceptSum[:])

	_ = tlsConn.SetDeadline(time.Now().Add(wsDialTimeout))
	upgradeReq := "GET " + okxPublicWsPath + " HTTP/1.1\r\n" +
		"Host: " + okxPublicWsHost + "\r\n" +
		"Upgrade: websocket\r\n" +
		"Connection: Upgrade\r\n" +
		"Sec-WebSocket-Key: " + secKey + "\r\n" +
		"Sec-WebSocket-Version: 13\r\n" +
		"User-Agent: aether-v9-gateway/9.0\r\n\r\n"

	if _, err := io.WriteString(tlsConn, upgradeReq); err != nil {
		_ = tlsConn.Close()
		return nil, fmt.Errorf("ws upgrade write: %w", err)
	}

	br := bufio.NewReaderSize(tlsConn, 64*1024)
	resp, err := http.ReadResponse(br, targetReq)
	if err != nil {
		_ = tlsConn.Close()
		return nil, fmt.Errorf("ws upgrade read: %w", err)
	}
	if resp.StatusCode != http.StatusSwitchingProtocols {
		_ = tlsConn.Close()
		return nil, fmt.Errorf("ws upgrade status %d", resp.StatusCode)
	}
	if strings.TrimSpace(resp.Header.Get("Sec-WebSocket-Accept")) != expectedAccept {
		_ = tlsConn.Close()
		return nil, errors.New("ws Sec-WebSocket-Accept mismatch")
	}
	_ = tlsConn.SetDeadline(time.Time{})

	return &wsClient{
		conn: tlsConn,
		br:   br,
	}, nil
}

func (c *wsClient) Close() error {
	return c.conn.Close()
}

// writeMaskedFrame writes an RFC-6455 client-masked frame with a hard write deadline.
func (c *wsClient) writeMaskedFrame(opcode byte, payload []byte) error {
	c.writeMu.Lock()
	defer c.writeMu.Unlock()

	var mask [4]byte
	if _, err := io.ReadFull(rand.Reader, mask[:]); err != nil {
		return err
	}

	n := len(payload)
	header := make([]byte, 0, 14)
	header = append(header, 0x80|(opcode&0x0F))
	switch {
	case n <= 125:
		header = append(header, 0x80|byte(n))
	case n <= 65535:
		header = append(header, 0x80|126, 0, 0)
		binary.BigEndian.PutUint16(header[len(header)-2:], uint16(n))
	default:
		header = append(header, 0x80|127, 0, 0, 0, 0, 0, 0, 0, 0)
		binary.BigEndian.PutUint64(header[len(header)-8:], uint64(n))
	}
	header = append(header, mask[:]...)

	frame := make([]byte, len(header)+n)
	copy(frame, header)
	masked := frame[len(header):]
	for i := 0; i < n; i++ {
		masked[i] = payload[i] ^ mask[i&3]
	}

	_ = c.conn.SetWriteDeadline(time.Now().Add(wsWriteTimeout))
	for written := 0; written < len(frame); {
		nw, err := c.conn.Write(frame[written:])
		if err != nil {
			return err
		}
		written += nw
	}
	return nil
}

// readMessage reads one complete RFC-6455 message, handling control frames (ping/pong/close) and fragmentation.
func (c *wsClient) readMessage() (byte, []byte, error) {
	var (
		msgOpcode byte
		msgBuf    []byte
		inFrag    bool
	)

	for {
		_ = c.conn.SetReadDeadline(time.Now().Add(wsReadTimeout))
		var hdr [2]byte
		if _, err := io.ReadFull(c.br, hdr[:]); err != nil {
			return 0, nil, err
		}

		fin := (hdr[0] & 0x80) != 0
		opcode := hdr[0] & 0x0F
		masked := (hdr[1] & 0x80) != 0
		payloadLen := uint64(hdr[1] & 0x7F)

		switch payloadLen {
		case 126:
			var ext [2]byte
			if _, err := io.ReadFull(c.br, ext[:]); err != nil {
				return 0, nil, err
			}
			payloadLen = uint64(binary.BigEndian.Uint16(ext[:]))
		case 127:
			var ext [8]byte
			if _, err := io.ReadFull(c.br, ext[:]); err != nil {
				return 0, nil, err
			}
			payloadLen = binary.BigEndian.Uint64(ext[:])
		}

		if payloadLen > maxWSFrameBytes || uint64(len(msgBuf))+payloadLen > maxWSFrameBytes {
			return 0, nil, fmt.Errorf("ws frame too large: %d", payloadLen)
		}

		var maskKey [4]byte
		if masked {
			if _, err := io.ReadFull(c.br, maskKey[:]); err != nil {
				return 0, nil, err
			}
		}

		payload := make([]byte, int(payloadLen))
		if payloadLen > 0 {
			if _, err := io.ReadFull(c.br, payload); err != nil {
				return 0, nil, err
			}
			if masked {
				for i := range payload {
					payload[i] ^= maskKey[i&3]
				}
			}
		}

		// Control frames can arrive mid-fragmentation per RFC-6455 §5.5.
		switch opcode {
		case 0x8: // Close
			_ = c.writeMaskedFrame(0x8, nil)
			return 0x8, nil, io.EOF
		case 0x9: // Ping
			_ = c.writeMaskedFrame(0xA, payload)
			continue
		case 0xA: // Pong
			continue
		case 0x0: // Continuation
			if !inFrag {
				return 0, nil, errors.New("unexpected ws continuation frame")
			}
			msgBuf = append(msgBuf, payload...)
			if fin {
				return msgOpcode, msgBuf, nil
			}
		case 0x1, 0x2: // Text or Binary
			if fin && !inFrag {
				return opcode, payload, nil
			}
			inFrag = true
			msgOpcode = opcode
			msgBuf = append(msgBuf[:0], payload...)
		default:
			return 0, nil, fmt.Errorf("unsupported ws opcode %d", opcode)
		}
	}
}

func (f *Feed) subscribeOkxStreams(ws *wsClient) error {
	type subArg struct {
		Channel string `json:"channel"`
		InstId  string `json:"instId"`
	}
	type subMsg struct {
		Op   string   `json:"op"`
		Args []subArg `json:"args"`
	}

	for _, ch := range []string{"tickers", "books5"} {
		args := make([]subArg, 0, len(contracts.ActiveSwaps24))
		for _, id := range contracts.ActiveSwaps24 {
			args = append(args, subArg{Channel: ch, InstId: id})
		}
		raw, err := json.Marshal(subMsg{Op: "subscribe", Args: args})
		if err != nil {
			return err
		}
		if err := ws.writeMaskedFrame(0x1, raw); err != nil {
			return err
		}
	}
	return nil
}

func (f *Feed) handleWsMessage(payload []byte) {
	if len(payload) == 0 || string(payload) == "pong" {
		return
	}
	var msg struct {
		Event string `json:"event"`
		Arg   struct {
			Channel string `json:"channel"`
			InstId  string `json:"instId"`
		} `json:"arg"`
		Data json.RawMessage `json:"data"`
	}
	if err := json.Unmarshal(payload, &msg); err != nil || msg.Event != "" {
		return
	}
	instId := msg.Arg.InstId
	if !activeSwapSet[instId] || len(msg.Data) == 0 {
		return
	}

	nowMs := time.Now().UnixMilli()
	switch msg.Arg.Channel {
	case "tickers":
		var rows []struct {
			Last    string `json:"last"`
			AskPx   string `json:"askPx"`
			AskSz   string `json:"askSz"`
			BidPx   string `json:"bidPx"`
			BidSz   string `json:"bidSz"`
			Open24h string `json:"open24h"`
			Ts      string `json:"ts"`
		}
		if err := json.Unmarshal(msg.Data, &rows); err != nil || len(rows) == 0 {
			return
		}
		tk := rows[0]
		f.mu.Lock()
		q := f.quotes[instId]
		q.InstId = instId
		if v := parseStrFloat(tk.BidPx); v > 0 {
			q.Bid1 = v
		}
		if v := parseStrFloat(tk.BidSz); v >= 0 {
			q.BidSz1 = v
		}
		if v := parseStrFloat(tk.AskPx); v > 0 {
			q.Ask1 = v
		}
		if v := parseStrFloat(tk.AskSz); v >= 0 {
			q.AskSz1 = v
		}
		if v := parseStrFloat(tk.Last); v > 0 {
			q.LastPx = v
		}
		if v := parseStrFloat(tk.Open24h); v > 0 {
			q.Open24h = v
		}
		if q.MarkPx <= 0 {
			if q.Bid1 > 0 && q.Ask1 > 0 {
				q.MarkPx = 0.5 * (q.Bid1 + q.Ask1)
			} else if q.LastPx > 0 {
				q.MarkPx = q.LastPx
			}
		}
		if ts := parseStrInt64(tk.Ts); ts > 0 {
			q.TsMs = ts
		} else {
			q.TsMs = nowMs
		}
		f.quotes[instId] = q
		f.updatedAtMs = nowMs
		f.mu.Unlock()
		f.lastWsTickMs.Store(nowMs)

	case "books5":
		var rows []struct {
			Asks [][]string `json:"asks"`
			Bids [][]string `json:"bids"`
			Ts   string     `json:"ts"`
		}
		if err := json.Unmarshal(msg.Data, &rows); err != nil || len(rows) == 0 {
			return
		}
		b1, bs1, a1, as1, dBid, dAsk := computeBookDepth5(instId, rows[0].Bids, rows[0].Asks)
		f.mu.Lock()
		q := f.quotes[instId]
		q.InstId = instId
		if b1 > 0 {
			q.Bid1 = b1
			q.BidSz1 = bs1
		}
		if a1 > 0 {
			q.Ask1 = a1
			q.AskSz1 = as1
		}
		if dBid > 0 {
			q.Depth5BidUsd = dBid
		}
		if dAsk > 0 {
			q.Depth5AskUsd = dAsk
		}
		if q.MarkPx <= 0 && q.Bid1 > 0 && q.Ask1 > 0 {
			q.MarkPx = 0.5 * (q.Bid1 + q.Ask1)
		}
		if ts := parseStrInt64(rows[0].Ts); ts > 0 {
			q.TsMs = ts
		} else {
			q.TsMs = nowMs
		}
		f.quotes[instId] = q
		f.updatedAtMs = nowMs
		f.mu.Unlock()
		f.lastWsBookMs.Store(nowMs)
	}
}

func (f *Feed) runWsSessionOnce(ctx context.Context) error {
	ws, err := dialOkxPublicWS(ctx)
	if err != nil {
		return err
	}
	defer ws.Close()

	if err := f.subscribeOkxStreams(ws); err != nil {
		return err
	}

	done := make(chan struct{})
	defer close(done)

	// Cancel watcher + 15s OKX keepalive ping loop.
	go func() {
		pingTicker := time.NewTicker(wsPingInterval)
		defer pingTicker.Stop()
		for {
			select {
			case <-ctx.Done():
				_ = ws.Close()
				return
			case <-done:
				return
			case <-pingTicker.C:
				if err := ws.writeMaskedFrame(0x1, []byte("ping")); err != nil {
					_ = ws.Close()
					return
				}
			}
		}
	}()

	for {
		opcode, payload, err := ws.readMessage()
		if err != nil {
			return err
		}
		if opcode == 0x1 {
			f.handleWsMessage(payload)
		}
	}
}

func (f *Feed) nextRotatingBookSlice(batchSize int) []string {
	n := len(contracts.ActiveSwaps24)
	if batchSize >= n {
		return slices.Clone(contracts.ActiveSwaps24)
	}
	start := int((f.bookRoundIdx.Add(1) - 1) * uint64(batchSize) % uint64(n))
	out := make([]string, 0, batchSize)
	for i := 0; i < batchSize; i++ {
		out = append(out, contracts.ActiveSwaps24[(start+i)%n])
	}
	return out
}

// RunBackgroundLoop runs the resilient dual-path market engine:
//  1. Pure-stdlib TLS RFC-6455 WebSocket stream to wss://ws.okx.com:8443/ws/v5/public (tickers + books5, HTTP CONNECT proxy aware).
//  2. Continuous 2s SyncTickersAndBooks + 60s SyncIncrementalCandles + 5m SyncIntel loop so proxy WS drops never interrupt coverage.
func (f *Feed) RunBackgroundLoop(ctx context.Context) {
	tickDur := 2 * time.Second
	candleDur := 60 * time.Second
	intelDur := 5 * time.Minute
	if f.cfg != nil {
		if f.cfg.Autonomous.MarketTickIntervalMs >= 500 {
			tickDur = time.Duration(f.cfg.Autonomous.MarketTickIntervalMs) * time.Millisecond
		}
		if f.cfg.Autonomous.CandleSyncIntervalMs >= 5_000 {
			candleDur = time.Duration(f.cfg.Autonomous.CandleSyncIntervalMs) * time.Millisecond
		}
	}

	var wg sync.WaitGroup
	wg.Add(2)

	// Goroutine 1: Auto-reconnecting OKX public WebSocket stream.
	go func() {
		defer wg.Done()
		backoff := 1 * time.Second
		for {
			if ctx.Err() != nil {
				return
			}
			started := time.Now()
			_ = f.runWsSessionOnce(ctx)
			if ctx.Err() != nil {
				return
			}
			if time.Since(started) > 30*time.Second {
				backoff = 1 * time.Second
			}
			timer := time.NewTimer(backoff)
			select {
			case <-ctx.Done():
				timer.Stop()
				return
			case <-timer.C:
			}
			backoff = min(20*time.Second, backoff*2)
		}
	}()

	// Goroutine 2: Resilient 2s ticker/book + 60s incremental candle + 5m intel REST loop.
	go func() {
		defer wg.Done()

		// Immediate warm hydration on loop start.
		_ = f.SyncTickersAndBooks(ctx, nil)
		_, _ = f.SyncIncrementalCandles(ctx)
		_ = f.SyncIntel(ctx)

		marketTicker := time.NewTicker(tickDur)
		candleTicker := time.NewTicker(candleDur)
		intelTicker := time.NewTicker(intelDur)
		defer marketTicker.Stop()
		defer candleTicker.Stop()
		defer intelTicker.Stop()

		for {
			select {
			case <-ctx.Done():
				return
			case <-marketTicker.C:
				// Always refresh batch mark-prices & tickers (<150ms, 2 REST calls).
				_ = f.syncBatchTickersAndMarks(ctx)
				// When WS books5 is not actively streaming (e.g. proxy dropped WS upgrade),
				// refresh L2 books via REST in 12-symbol rotating halves (full 24 every 4s at only 6 req/s).
				if time.Now().UnixMilli()-f.lastWsBookMs.Load() > 5_000 {
					_ = f.syncBooksForSymbols(ctx, f.nextRotatingBookSlice(12))
				}
				_ = f.persistLiveMarket()
			case <-candleTicker.C:
				_, _ = f.SyncIncrementalCandles(ctx)
			case <-intelTicker.C:
				_ = f.SyncIntel(ctx)
			}
		}
	}()

	wg.Wait()
}
