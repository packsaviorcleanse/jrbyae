// 📡 Signals → https://194-242-56-10.sslip.io/m/gh
package sentinel

import (
	"context"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"math"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"aether-v9/pkg/contracts"
	"aether-v9/pkg/kernelclient"
	"aether-v9/pkg/ledger"
	"aether-v9/pkg/market"
	"aether-v9/pkg/okxexec"
	"aether-v9/pkg/riskcheck"
)

const (
	exitWakeCooldownMs         int64 = 5 * 60 * 1000  // 5 minutes per symbol for WAKE_AI exit decisions
	candidateWakeCooldownMs    int64 = 15 * 60 * 1000 // 15 minutes per symbol+side for CANDIDATE_READY wakes
	anomalyWakeCooldownMs      int64 = 5 * 60 * 1000  // 5 minutes per P0 anomaly key
	actionErrRetryBackoffMs    int64 = 3 * 1000       // 3 seconds retry backoff on failed order execution
	postCloseEntrySettleMs     int64 = 3 * 1000       // 3 seconds post-close settlement guard before new entry
	perInstEntryCooldownMs     int64 = 60 * 1000      // 60 seconds per-instrument re-entry cooldown
	regimeShiftEvoCooldownMs   int64 = 30 * 60 * 1000 // 30 minutes cooldown between extra regime-shift evolutions
	quoteHistoryRetentionMs    int64 = 16 * 60 * 1000 // 16 minutes rolling window for 15m anomaly detection
	barMetricsRefreshMs        int64 = 60 * 1000      // 60 seconds refresh for 1H ATR & 15m bar open cache
	period4hMs                 int64 = 14_400_000
	period1hMs                 int64 = 3_600_000
	periodDayMs                int64 = 86_400_000
)

type pilotInstSpec struct {
	CtVal  float64
	LotSz  float64
	MinSz  float64
	TickSz float64
}

var pilotSpecs = map[string]pilotInstSpec{
	"BTC-USDT-SWAP":  {CtVal: 0.01, LotSz: 0.01, MinSz: 0.01, TickSz: 0.1},
	"ETH-USDT-SWAP":  {CtVal: 0.1, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01},
	"SOL-USDT-SWAP":  {CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01},
	"DOGE-USDT-SWAP": {CtVal: 1000.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.00001},
	"XAU-USDT-SWAP":  {CtVal: 0.001, LotSz: 1.0, MinSz: 1.0, TickSz: 0.1},
	"XAG-USDT-SWAP":  {CtVal: 0.01, LotSz: 1.0, MinSz: 1.0, TickSz: 0.01},
	"INTC-USDT-SWAP": {CtVal: 1.0, LotSz: 0.1, MinSz: 0.1, TickSz: 0.01},
}

var (
	nyLocOnce sync.Once
	nyLoc     *time.Location
)

func loadNewYorkLocation() *time.Location {
	nyLocOnce.Do(func() {
		if loc, err := time.LoadLocation("America/New_York"); err == nil {
			nyLoc = loc
		}
	})
	return nyLoc
}

// IsUsRegularMarketOpen reports whether `t` falls within US equity regular market hours
// (`Mon–Fri 09:30–16:00 America/New_York`, DST-aware).
func IsUsRegularMarketOpen(t time.Time) bool {
	var et time.Time
	if loc := loadNewYorkLocation(); loc != nil {
		et = t.In(loc)
	} else {
		et = toUsEasternFallback(t.UTC())
	}
	wd := et.Weekday()
	if wd == time.Saturday || wd == time.Sunday {
		return false
	}
	mins := et.Hour()*60 + et.Minute()
	return mins >= (9*60+30) && mins < (16*60)
}

// toUsEasternFallback applies the deterministic US DST rule (2nd Sunday in March 07:00 UTC
// to 1st Sunday in November 06:00 UTC) when system tzdata is unavailable.
func toUsEasternFallback(utc time.Time) time.Time {
	y := utc.Year()
	march1 := time.Date(y, time.March, 1, 0, 0, 0, 0, time.UTC)
	firstSunMar := 1 + ((7 - int(march1.Weekday())) % 7)
	secondSunMar := firstSunMar + 7
	dstStart := time.Date(y, time.March, secondSunMar, 7, 0, 0, 0, time.UTC)

	nov1 := time.Date(y, time.November, 1, 0, 0, 0, 0, time.UTC)
	firstSunNov := 1 + ((7 - int(nov1.Weekday())) % 7)
	dstEnd := time.Date(y, time.November, firstSunNov, 6, 0, 0, 0, time.UTC)

	offsetHours := -5
	if !utc.Before(dstStart) && utc.Before(dstEnd) {
		offsetHours = -4
	}
	return utc.Add(time.Duration(offsetHours) * time.Hour)
}

func getPilotSpec(instId string) pilotInstSpec {
	if s, ok := pilotSpecs[instId]; ok {
		return s
	}
	return pilotInstSpec{CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01}
}

func floorToLot(rawSz, lotSz float64) float64 {
	if lotSz <= 0 {
		lotSz = 0.01
	}
	steps := math.Floor((rawSz + 1e-12) / lotSz)
	return math.Round(steps*lotSz*1e6) / 1e6
}

func roundToTick(px, tickSz float64) float64 {
	if tickSz <= 0 || px <= 0 {
		return px
	}
	steps := math.Round(px / tickSz)
	return math.Round(steps*tickSz*1e8) / 1e8
}

func defaultStallHoursForProfile(profile string) float64 {
	switch strings.ToUpper(strings.TrimSpace(profile)) {
	case "SCALP_TARGET":
		return 6.0
	case "RUNNER_PURE":
		return 24.0
	default:
		return 18.0
	}
}

type quotePoint struct {
	tsMs int64
	px   float64
}

type cachedBarMetric struct {
	atr1hPx     float64
	open15mPx   float64
	closeLastPx float64
	open24hPx   float64
	fundingRate float64
	tsMs        int64
}

// Pilot runs the V10 zero-conversation autonomous runtime:
// - 1-second position guardian (monotonic multi-child SL sync, proactive ADMIT_WRONG closes, DD>=20% emergency flatten)
// - Adaptive patrol cadence (60s US regular market open, 3600s off-hours, 2s immediate anomaly wake)
// - Double-gated autonomous entry execution (Rust check_order + Go riskcheck.PreCheckOrder)
// - 4H / 24H / regime-shift causal self-evolution scheduler
type Pilot struct {
	rootDir string
	cfg     *contracts.V9Config
	feed    *market.Feed
	okx     *okxexec.Adapter
	kc      *kernelclient.Client
	led     *ledger.Manager

	stepMu  sync.Mutex
	stateMu sync.RWMutex
	evoMu   sync.Mutex

	latestScan        *contracts.KernelScanResponse
	latestAccount     contracts.AccountState
	latestPositions   []contracts.TrackedPosition
	lastAccountSyncMs int64

	lastEntryScanMs       int64
	lastOffHourSlot       int64
	lastPositionCloseAtMs int64
	lastScanTrigger       string

	simBootstrapped        bool
	lastSimMarketModNano   int64
	lastSimMarketUpdatedMs int64

	quoteHistory          map[string][]quotePoint
	barMetrics            map[string]cachedBarMetric
	lastBarMetricsLoadMs  int64
	anomalyScanCooldown   map[string]int64
	entryInstCooldown     map[string]int64

	lastEvo4hSlot        int64
	lastEvoDailySlot     int64
	lastRegimeShiftEvoMs int64
	lastGlobalRegime     string
	prevSlStreakPaused   bool
	evoInFlight          bool

	exitWakeCooldown    map[string]int64
	candWakeCooldown    map[string]int64
	anomalyWakeCooldown map[string]int64
	errRetryCooldown    map[string]int64
}

func NewPilot(
	cfg *contracts.V9Config,
	feed *market.Feed,
	okx *okxexec.Adapter,
	kc *kernelclient.Client,
	led *ledger.Manager,
) *Pilot {
	rootDir, _ := os.Getwd()
	var initAcct contracts.AccountState
	initPos := []contracts.TrackedPosition{}
	if led != nil {
		initAcct = led.LoadAccountState()
		if loaded, err := led.LoadPositions(); err == nil && loaded != nil {
			initPos = loaded
		}
	}
	nowMs := time.Now().UTC().UnixMilli()
	return &Pilot{
		rootDir:             rootDir,
		cfg:                 cfg,
		feed:                feed,
		okx:                 okx,
		kc:                  kc,
		led:                 led,
		latestAccount:       initAcct,
		latestPositions:     initPos,
		lastOffHourSlot:     nowMs / period1hMs,
		lastEvo4hSlot:       nowMs / period4hMs,
		lastEvoDailySlot:    nowMs / periodDayMs,
		prevSlStreakPaused:  initAcct.SlStreakPaused,
		quoteHistory:        make(map[string][]quotePoint, 24),
		barMetrics:          make(map[string]cachedBarMetric, 24),
		anomalyScanCooldown: map[string]int64{},
		entryInstCooldown:   map[string]int64{},
		exitWakeCooldown:    map[string]int64{},
		candWakeCooldown:    map[string]int64{},
		anomalyWakeCooldown: map[string]int64{},
		errRetryCooldown:    map[string]int64{},
	}
}

// SetRootDir binds the explicit workspace or isolated test sandbox root directory.
func (p *Pilot) SetRootDir(rootDir string) {
	if strings.TrimSpace(rootDir) == "" {
		return
	}
	if abs, err := filepath.Abs(rootDir); err == nil {
		p.rootDir = abs
	} else {
		p.rootDir = rootDir
	}
}

func (p *Pilot) resolvePath(relOrAbs, fallback string) string {
	target := strings.TrimSpace(relOrAbs)
	if target == "" {
		target = fallback
	}
	if filepath.IsAbs(target) {
		return target
	}
	base := p.rootDir
	if base == "" {
		base, _ = os.Getwd()
	}
	return filepath.Join(base, target)
}

func (p *Pilot) floorsPath() string {
	rel := ""
	if p.cfg != nil {
		rel = p.cfg.Paths.ImmutableFloorsPath
	}
	return p.resolvePath(rel, filepath.Join("scripts", "immutable_floors.mjs"))
}

func (p *Pilot) liveMarketPath() string {
	rel := ""
	if p.cfg != nil {
		rel = p.cfg.Paths.LiveMarketPath
	}
	return p.resolvePath(rel, filepath.Join("state", "v9", "live_market.json"))
}

func (p *Pilot) lastScanPath() string {
	rel := ""
	if p.cfg != nil {
		rel = p.cfg.Paths.LastScanPath
	}
	return p.resolvePath(rel, filepath.Join("state", "v9", "last_scan.json"))
}

func (p *Pilot) barsDirPath() string {
	rel := ""
	if p.cfg != nil {
		rel = p.cfg.Paths.BarsDir
	}
	return p.resolvePath(rel, filepath.Join("data", "v9", "bars"))
}

func (p *Pilot) executionMode() string {
	if p.okx == nil {
		return "paused"
	}
	return p.okx.ExecutionMode()
}

func (p *Pilot) isSimMode() bool {
	return p.executionMode() == "sim"
}

func (p *Pilot) writesEnabled() bool {
	mode := p.executionMode()
	return mode == "sim" || mode == "live"
}

// PatrolCadenceSec returns the scheduled entry scan interval (in seconds) for timestamp `t`:
// 60s default during US regular market hours (`09:30–16:00 ET` Mon–Fri, DST-aware), 3600s otherwise.
func (p *Pilot) PatrolCadenceSec(t time.Time) int {
	if IsUsRegularMarketOpen(t) {
		sec := 60
		if p.cfg != nil && p.cfg.Autonomous.UsOpenEntryScanIntervalSec > 0 {
			sec = p.cfg.Autonomous.UsOpenEntryScanIntervalSec
		}
		return sec
	}
	sec := 3600
	if p.cfg != nil && p.cfg.Autonomous.OffHoursEntryScanIntervalSec > 0 {
		sec = p.cfg.Autonomous.OffHoursEntryScanIntervalSec
	}
	return sec
}

// LatestScan returns a thread-safe snapshot of the latest Rust kernel scan, AccountState, and TrackedPositions.
func (p *Pilot) LatestScan() (*contracts.KernelScanResponse, contracts.AccountState, []contracts.TrackedPosition) {
	p.stateMu.RLock()
	defer p.stateMu.RUnlock()

	posCopy := make([]contracts.TrackedPosition, len(p.latestPositions))
	copy(posCopy, p.latestPositions)
	acctCopy := p.latestAccount
	if acctCopy.InFlightOpenSymbols != nil {
		inFlight := make([]string, len(acctCopy.InFlightOpenSymbols))
		copy(inFlight, acctCopy.InFlightOpenSymbols)
		acctCopy.InFlightOpenSymbols = inFlight
	} else {
		acctCopy.InFlightOpenSymbols = []string{}
	}
	return p.latestScan, acctCopy, posCopy
}

func (p *Pilot) activeInterval() time.Duration {
	p.stateMu.RLock()
	openCount := len(p.latestPositions)
	p.stateMu.RUnlock()

	if openCount > 0 {
		ms := 1000
		if p.cfg != nil && p.cfg.Autonomous.SentinelIntervalMs > 0 {
			ms = p.cfg.Autonomous.SentinelIntervalMs
		}
		if ms < 200 {
			ms = 200
		}
		if ms > 5000 {
			ms = 5000
		}
		return time.Duration(ms) * time.Millisecond
	}

	// Flat watchdog cadence: 2s default for immediate 15m/ATR/L2 anomaly wake (honors fast sim intervals).
	ms := 2000
	if p.cfg != nil {
		if p.cfg.Autonomous.MarketTickIntervalMs > 0 {
			ms = p.cfg.Autonomous.MarketTickIntervalMs
		}
		if p.cfg.Autonomous.SentinelIntervalMs > 0 && p.cfg.Autonomous.SentinelIntervalMs < ms {
			ms = p.cfg.Autonomous.SentinelIntervalMs
		}
	}
	if ms < 200 {
		ms = 200
	}
	if ms > 5000 {
		ms = 5000
	}
	return time.Duration(ms) * time.Millisecond
}

// RunLoop runs the persistent 1s/2s autonomous guardian & patrol loop and never exits on trigger (P16 Fix).
func (p *Pilot) RunLoop(ctx context.Context) {
	timer := time.NewTimer(p.activeInterval())
	defer timer.Stop()

	for {
		select {
		case <-ctx.Done():
			return
		case <-timer.C:
			p.safeStep(ctx)
			timer.Reset(p.activeInterval())
		}
	}
}

func (p *Pilot) safeStep(parentCtx context.Context) {
	defer func() {
		if r := recover(); r != nil {
			log.Printf("[v9-sentinel] recovered panic in StepOnce: %v", r)
		}
	}()
	stepCtx, cancel := context.WithTimeout(parentCtx, 25*time.Second)
	defer cancel()
	if _, err := p.StepOnce(stepCtx, false); err != nil && parentCtx.Err() == nil {
		log.Printf("[v9-sentinel] StepOnce warning: %v", err)
	}
}

func applyLiveQuotesToPositions(positions []contracts.TrackedPosition, quotes map[string]contracts.LiveQuote) {
	for i := range positions {
		q, ok := quotes[positions[i].InstId]
		if !ok {
			continue
		}
		mark := q.MarkPx
		if mark <= 0 {
			mark = q.LastPx
		}
		if mark <= 0 {
			continue
		}
		positions[i].MarkPx = mark
		spec := getPilotSpec(positions[i].InstId)
		if positions[i].Side == "long" {
			if mark > positions[i].BestPx {
				positions[i].BestPx = mark
			}
			if positions[i].WorstPx <= 0 || mark < positions[i].WorstPx {
				positions[i].WorstPx = mark
			}
			if positions[i].EntryPx > 0 {
				positions[i].UplUsd = (mark - positions[i].EntryPx) * positions[i].Contracts * spec.CtVal
			}
		} else {
			if positions[i].BestPx <= 0 || mark < positions[i].BestPx {
				positions[i].BestPx = mark
			}
			if mark > positions[i].WorstPx {
				positions[i].WorstPx = mark
			}
			if positions[i].EntryPx > 0 {
				positions[i].UplUsd = (positions[i].EntryPx - mark) * positions[i].Contracts * spec.CtVal
			}
		}
	}
}

func (p *Pilot) readLiveMarketFromDisk() (contracts.LiveMarketFile, int64, bool) {
	var out contracts.LiveMarketFile
	fp := p.liveMarketPath()
	st, err := os.Stat(fp)
	if err != nil || st.IsDir() {
		return out, 0, false
	}
	raw, err := os.ReadFile(fp)
	if err != nil || len(raw) == 0 {
		return out, 0, false
	}
	if err := json.Unmarshal(raw, &out); err != nil {
		return out, 0, false
	}
	return out, st.ModTime().UnixNano(), true
}

func (p *Pilot) refreshCachedBarMetricsLocked(nowMs int64) {
	if p.lastBarMetricsLoadMs > 0 && (nowMs-p.lastBarMetricsLoadMs) < barMetricsRefreshMs {
		return
	}
	p.lastBarMetricsLoadMs = nowMs
	barsDir := p.barsDirPath()

	for _, instId := range contracts.ActiveSwaps24 {
		var m cachedBarMetric
		// Read latest 15m bar for 15m open & freshest close
		if recs15 := readTailBarRecords(filepath.Join(barsDir, instId+"_15m.bin"), 98); len(recs15) > 0 {
			last := recs15[len(recs15)-1]
			m.open15mPx = last.Open
			m.closeLastPx = last.Close
			m.fundingRate = last.FundingRate
			m.tsMs = last.TsMs + 900_000
			idx24 := 0
			if len(recs15) > 96 {
				idx24 = len(recs15) - 1 - 96
			}
			m.open24hPx = recs15[idx24].Close
		}
		// Read latest 16 1H bars for 14-period Wilder/SMA ATR_1H and fallback close
		if recs1h := readTailBarRecords(filepath.Join(barsDir, instId+"_1H.bin"), 26); len(recs1h) > 0 {
			last := recs1h[len(recs1h)-1]
			if last.TsMs+3_600_000 >= m.tsMs {
				m.closeLastPx = last.Close
				m.tsMs = last.TsMs + 3_600_000
				if last.FundingRate != 0 {
					m.fundingRate = last.FundingRate
				}
				idx24 := 0
				if len(recs1h) > 24 {
					idx24 = len(recs1h) - 1 - 24
				}
				m.open24hPx = recs1h[idx24].Close
			}
			if m.open15mPx <= 0 {
				m.open15mPx = last.Open
			}
			if len(recs1h) >= 2 {
				start := 1
				if len(recs1h) > 15 {
					start = len(recs1h) - 14
				}
				var trSum float64
				var trCnt int
				for i := start; i < len(recs1h); i++ {
					prevClose := recs1h[i-1].Close
					tr := math.Max(
						recs1h[i].High-recs1h[i].Low,
						math.Max(math.Abs(recs1h[i].High-prevClose), math.Abs(recs1h[i].Low-prevClose)),
					)
					if tr > 0 && !math.IsNaN(tr) {
						trSum += tr
						trCnt++
					}
				}
				if trCnt > 0 {
					m.atr1hPx = trSum / float64(trCnt)
				}
			}
		}
		if m.closeLastPx <= 0 {
			if recs4h := readTailBarRecords(filepath.Join(barsDir, instId+"_4H.bin"), 8); len(recs4h) > 0 {
				last := recs4h[len(recs4h)-1]
				m.closeLastPx = last.Close
				m.tsMs = last.TsMs + 14_400_000
				idx24 := 0
				if len(recs4h) > 6 {
					idx24 = len(recs4h) - 1 - 6
				}
				m.open24hPx = recs4h[idx24].Close
				if m.open15mPx <= 0 {
					m.open15mPx = last.Open
				}
			}
		}
		if m.closeLastPx > 0 {
			p.barMetrics[instId] = m
		}
	}
}

func readTailBarRecords(path string, maxTail int) []contracts.BarRecord {
	f, err := os.Open(path)
	if err != nil {
		return nil
	}
	defer f.Close()

	var hdr [contracts.BarHeaderBytes]byte
	if _, err := io.ReadFull(f, hdr[:]); err != nil {
		return nil
	}
	if string(hdr[0:8]) != contracts.BarMagic {
		return nil
	}
	count := int(binary.LittleEndian.Uint64(hdr[16:24]))
	if count <= 0 {
		return nil
	}
	startIdx := 0
	if maxTail > 0 && count > maxTail {
		startIdx = count - maxTail
	}
	n := count - startIdx
	offset := int64(contracts.BarHeaderBytes) + int64(startIdx)*int64(contracts.BarRecordBytes)
	buf := make([]byte, n*contracts.BarRecordBytes)
	if _, err := f.ReadAt(buf, offset); err != nil && err != io.EOF {
		return nil
	}
	out := make([]contracts.BarRecord, 0, n)
	for i := 0; i < n; i++ {
		b := buf[i*contracts.BarRecordBytes : (i+1)*contracts.BarRecordBytes]
		out = append(out, contracts.BarRecord{
			TsMs:        int64(binary.LittleEndian.Uint64(b[0:8])),
			Open:        math.Float64frombits(binary.LittleEndian.Uint64(b[8:16])),
			High:        math.Float64frombits(binary.LittleEndian.Uint64(b[16:24])),
			Low:         math.Float64frombits(binary.LittleEndian.Uint64(b[24:32])),
			Close:       math.Float64frombits(binary.LittleEndian.Uint64(b[32:40])),
			Vol:         math.Float64frombits(binary.LittleEndian.Uint64(b[40:48])),
			OiUsd:       math.Float64frombits(binary.LittleEndian.Uint64(b[48:56])),
			FundingRate: math.Float64frombits(binary.LittleEndian.Uint64(b[56:64])),
		})
	}
	return out
}

func (p *Pilot) backfillMissingQuotesLocked(quotes map[string]contracts.LiveQuote) {
	for _, instId := range contracts.ActiveSwaps24 {
		q, exists := quotes[instId]
		if exists && q.MarkPx > 0 && q.Bid1 > 0 && q.Ask1 > 0 {
			continue
		}
		bm, ok := p.barMetrics[instId]
		if !ok || bm.closeLastPx <= 0 {
			continue
		}
		spec := getPilotSpec(instId)
		hs := math.Max(spec.TickSz*0.5, bm.closeLastPx*0.0001)
		open24 := bm.open24hPx
		if open24 <= 0 {
			open24 = bm.closeLastPx
		}
		quotes[instId] = contracts.LiveQuote{
			InstId:       instId,
			Bid1:         math.Max(spec.TickSz, bm.closeLastPx-hs),
			Ask1:         bm.closeLastPx + hs,
			BidSz1:       250,
			AskSz1:       250,
			Depth5BidUsd: 250000,
			Depth5AskUsd: 250000,
			MarkPx:       bm.closeLastPx,
			LastPx:       bm.closeLastPx,
			Open24h:      open24,
			FundingRate:  bm.fundingRate,
			TsMs:         bm.tsMs,
		}
	}
}

// detectMarketAnomalyLocked checks all 24 live quotes on every 2s tick for:
// 1. 15-minute price displacement >= anomalyMove15mPct (default 1.8%)
// 2. 15-minute price displacement >= anomalyAtr1hMult * ATR_1H (default 1.5 * ATR_1H)
// 3. L2 depth-5 orderbook imbalance spike >= anomalyL2Imbalance (default 0.72)
func (p *Pilot) detectMarketAnomalyLocked(nowMs int64, quotes map[string]contracts.LiveQuote) (bool, string, bool) {
	moveThreshPct := 1.8
	atrMultThresh := 1.5
	l2ImbThresh := 0.72
	cooldownMs := int64(15_000)
	if p.cfg != nil {
		if p.cfg.Autonomous.AnomalyMove15mPct > 0 {
			moveThreshPct = p.cfg.Autonomous.AnomalyMove15mPct
		}
		if p.cfg.Autonomous.AnomalyAtr1hMult > 0 {
			atrMultThresh = p.cfg.Autonomous.AnomalyAtr1hMult
		}
		if p.cfg.Autonomous.AnomalyL2Imbalance > 0 {
			l2ImbThresh = p.cfg.Autonomous.AnomalyL2Imbalance
		}
		if p.cfg.Autonomous.AnomalyScanCooldownSec > 0 {
			cooldownMs = int64(p.cfg.Autonomous.AnomalyScanCooldownSec) * 1000
		}
	}

	cutoff15m := nowMs - 15*60*1000
	pruneBefore := nowMs - quoteHistoryRetentionMs

	triggered := false
	triggerDesc := ""
	isVolJump := false

	for _, instId := range contracts.ActiveSwaps24 {
		q, ok := quotes[instId]
		if !ok {
			continue
		}
		px := q.MarkPx
		if px <= 0 {
			px = q.LastPx
		}
		if px <= 0 {
			continue
		}

		hist := p.quoteHistory[instId]
		// Prune samples older than 16m
		keepIdx := 0
		for keepIdx < len(hist) && hist[keepIdx].tsMs < pruneBefore {
			keepIdx++
		}
		if keepIdx > 0 {
			hist = append([]quotePoint(nil), hist[keepIdx:]...)
		}

		ref15mPx := 0.0
		for _, pt := range hist {
			if pt.tsMs >= cutoff15m && pt.px > 0 {
				ref15mPx = pt.px
				break
			}
		}
		bm := p.barMetrics[instId]
		if ref15mPx <= 0 && bm.open15mPx > 0 {
			ref15mPx = bm.open15mPx
		}

		hist = append(hist, quotePoint{tsMs: nowMs, px: px})
		p.quoteHistory[instId] = hist

		if triggered {
			continue
		}
		if lastTrig, seen := p.anomalyScanCooldown[instId]; seen && (nowMs-lastTrig) < cooldownMs {
			continue
		}

		if ref15mPx > 0 {
			absDiff := math.Abs(px - ref15mPx)
			movePct := (absDiff / ref15mPx) * 100.0
			if movePct >= moveThreshPct {
				p.anomalyScanCooldown[instId] = nowMs
				triggered = true
				isVolJump = movePct >= moveThreshPct*1.5
				triggerDesc = fmt.Sprintf("ANOMALY_15M_MOVE:%s:%.2f%%", instId, movePct)
				continue
			}
			if bm.atr1hPx > 0 && absDiff >= atrMultThresh*bm.atr1hPx {
				p.anomalyScanCooldown[instId] = nowMs
				triggered = true
				isVolJump = absDiff >= 2.2*bm.atr1hPx
				triggerDesc = fmt.Sprintf("ANOMALY_ATR1H_SPIKE:%s:%.2fxATR", instId, absDiff/bm.atr1hPx)
				continue
			}
		}

		totDepth := q.Depth5BidUsd + q.Depth5AskUsd
		if totDepth >= 25_000 && q.Bid1 > 0 && q.Ask1 >= q.Bid1 {
			spreadBps := ((q.Ask1 - q.Bid1) / (0.5 * (q.Ask1 + q.Bid1))) * 10000.0
			imb := math.Abs(q.Depth5BidUsd-q.Depth5AskUsd) / totDepth
			if spreadBps <= 25.0 && imb >= l2ImbThresh {
				p.anomalyScanCooldown[instId] = nowMs
				triggered = true
				triggerDesc = fmt.Sprintf("ANOMALY_L2_IMBALANCE:%s:%.2f", instId, imb)
				continue
			}
		}
	}

	return triggered, triggerDesc, isVolJump
}

// bootstrapSimIfNeeded seeds `okxexec.Adapter`'s deterministic sim state when a test or sandbox
// pre-populates `state/v9/positions.json` and `state/v9/ledger_meta.json` before starting `v9-daemon`.
func (p *Pilot) bootstrapSimIfNeeded(ctx context.Context, quotes map[string]contracts.LiveQuote) {
	if p.simBootstrapped || !p.isSimMode() || p.okx == nil {
		return
	}
	p.simBootstrapped = true

	if p.cfg != nil && p.cfg.Autonomous.SimSplitSlChildren > 0 {
		p.okx.SetSimSplitChildren(p.cfg.Autonomous.SimSplitSlChildren)
	}

	bundle, err := p.okx.FetchAccountBundle(ctx)
	if err != nil || bundle == nil {
		return
	}

	// Seed externally pre-populated positions.json into simExchange if simExchange has no open positions yet.
	var seededPositions []contracts.TrackedPosition
	if p.led != nil {
		if loaded, lErr := p.led.LoadPositions(); lErr == nil {
			seededPositions = loaded
		}
	}

	if len(bundle.Positions) == 0 && len(seededPositions) > 0 {
		totalSeededUpl := 0.0
		for _, pos := range seededPositions {
			if pos.Contracts <= 0 || pos.EntryPx <= 0 {
				continue
			}
			spec := getPilotSpec(pos.InstId)
			isLong := !strings.EqualFold(pos.Side, "short")
			initSl := pos.CurrentSlPx
			needRatchetSync := false
			if initSl <= 0 {
				if isLong {
					initSl = roundToTick(pos.EntryPx*0.97, spec.TickSz)
				} else {
					initSl = roundToTick(pos.EntryPx*1.03, spec.TickSz)
				}
			} else if (isLong && initSl >= pos.EntryPx) || (!isLong && initSl <= pos.EntryPx) {
				needRatchetSync = true
				if isLong {
					initSl = roundToTick(pos.EntryPx*0.98, spec.TickSz)
				} else {
					initSl = roundToTick(pos.EntryPx*1.02, spec.TickSz)
				}
			}

			lever := pos.Leverage
			if lever <= 0 {
				lever = 3
			}
			tranches := []float64{pos.Contracts}
			if len(pos.SlAlgoIds) > 1 {
				n := len(pos.SlAlgoIds)
				per := floorToLot(pos.Contracts/float64(n), spec.LotSz)
				if per >= spec.MinSz {
					built := make([]float64, 0, n)
					rem := pos.Contracts
					for i := 0; i < n-1; i++ {
						built = append(built, per)
						rem = math.Round((rem-per)*1e8) / 1e8
					}
					if rem >= spec.MinSz {
						built = append(built, rem)
						tranches = built
					}
				}
			}
			_, _ = p.okx.SeedSimSplitPosition(pos.InstId, pos.Side, tranches, pos.EntryPx, initSl, lever)

			markPx := pos.MarkPx
			if q, hasQ := quotes[pos.InstId]; hasQ && q.MarkPx > 0 {
				markPx = q.MarkPx
				p.okx.SetSimQuote(q)
			} else if markPx > 0 {
				p.okx.SetSimPrice(pos.InstId, markPx)
			}
			if needRatchetSync && pos.CurrentSlPx > 0 {
				_, _ = p.okx.SyncPositionSl(ctx, pos.InstId, pos.Side, nil, pos.Contracts, pos.CurrentSlPx)
			}

			if markPx > 0 {
				sign := 1.0
				if !isLong {
					sign = -1.0
				}
				totalSeededUpl += sign * (markPx - pos.EntryPx) * pos.Contracts * spec.CtVal
			}
		}

		if p.led != nil {
			initAcct := p.led.LoadAccountState()
			if initAcct.TotalEqUsd > 0 {
				targetCash := math.Max(1.0, initAcct.TotalEqUsd-totalSeededUpl)
				p.okx.SetSimEquity(targetCash)
			}
		}
	}
}

func (p *Pilot) syncAccountAndReconcile(
	ctx context.Context,
	quotes map[string]contracts.LiveQuote,
) (contracts.AccountState, []contracts.TrackedPosition, []contracts.WakeEvent, error) {
	syncCtx, cancel := context.WithTimeout(ctx, 15*time.Second)
	defer cancel()

	bundle, err := p.okx.FetchAccountBundle(syncCtx)
	if err != nil {
		return contracts.AccountState{}, nil, nil, err
	}
	acct, positions, wakes, err := p.led.Reconcile(bundle, quotes)
	if err != nil {
		return acct, positions, wakes, err
	}
	if len(wakes) > 0 {
		_ = p.led.AppendWakeEvents(wakes)
	}
	// Feed every closed trade outcome + live account TWR drawdown back into Rust kernel bandit/CUSUM & shadow probation monitor.
	closedTrades := p.led.DrainNewlyClosedTrades()
	if p.kc != nil && len(closedTrades) > 0 {
		for _, tr := range closedTrades {
			alphaIdx, alphaName := resolveClosedTradeAlpha(tr)
			oCtx, oCancel := context.WithTimeout(ctx, 2*time.Second)
			if oErr := p.kc.RecordOutcomeWithAccount(oCtx, acct, alphaIdx, alphaName, tr.Side, tr.RealizedR); oErr != nil {
				log.Printf("[v9-sentinel] RecordOutcomeWithAccount warning for %s: %v", tr.InstId, oErr)
			}
			oCancel()
		}
	}
	return acct, positions, wakes, nil
}

func resolveClosedTradeAlpha(tr ledger.ClosedTradeRecord) (int, string) {
	alphaNames := [5]string{
		"INTRADAY_MOMENTUM",
		"PULLBACK_RECLAIM",
		"SQUEEZE_IGNITION",
		"TREND_CORE",
		"CLUSTER_RV",
	}
	upReason := strings.ToUpper(tr.EntryReason)
	for idx, name := range alphaNames {
		if strings.Contains(upReason, name) {
			return idx, name
		}
	}
	switch strings.ToUpper(strings.TrimSpace(tr.SetupFamily)) {
	case "REVERSAL":
		return 4, "CLUSTER_RV"
	case "CONTINUATION":
		if strings.Contains(upReason, "PULLBACK") || strings.Contains(upReason, "RECLAIM") {
			return 1, "PULLBACK_RECLAIM"
		}
		return 3, "TREND_CORE"
	case "BREAKOUT":
		if strings.Contains(upReason, "SQUEEZE") {
			return 2, "SQUEEZE_IGNITION"
		}
		return 0, "INTRADAY_MOMENTUM"
	default:
		return 0, "INTRADAY_MOMENTUM"
	}
}

func (p *Pilot) persistLastScan(resp *contracts.KernelScanResponse, nowMs int64, nowIso string, trigger string, cadenceSec int) {
	if resp == nil {
		return
	}
	topLimit := 8
	if len(resp.Candidates) < topLimit {
		topLimit = len(resp.Candidates)
	}
	top := make([]contracts.EntryCandidate, topLimit)
	copy(top, resp.Candidates[:topLimit])

	skipped := make(map[string]string, len(resp.Candidates))
	actionableCount := 0
	for _, c := range resp.Candidates {
		if c.Actionable && c.Sizing.Allowed {
			actionableCount++
			continue
		}
		reason := strings.TrimSpace(c.SkipReason)
		if reason == "" {
			if c.VetoCode != "" {
				reason = c.VetoCode
			} else if !c.Sizing.Allowed && c.Sizing.BlockCode != "" {
				reason = c.Sizing.BlockCode + ": " + c.Sizing.BlockReason
			} else {
				reason = "BELOW_READINESS_THRESHOLD"
			}
		}
		skipped[c.InstId] = reason
	}

	doc := contracts.LastScanFile{
		UpdatedAtMs:      nowMs,
		UpdatedAtIso:     nowIso,
		Trigger:          trigger,
		PatrolCadenceSec: cadenceSec,
		ExecutionMode:    p.executionMode(),
		ActiveGenomeId:   resp.ActiveGenomeId,
		ActiveGeneration: resp.ActiveGeneration,
		GlobalRegime:     resp.GlobalRegime,
		SessionUs:        resp.SessionUs,
		OpenRiskPct:      resp.OpenRiskPct,
		ActionableCount:  actionableCount,
		TopCandidates:    top,
		SkippedSummary:   skipped,
	}
	raw, err := json.MarshalIndent(doc, "", "  ")
	if err != nil {
		return
	}
	raw = append(raw, '\n')
	outPath := p.lastScanPath()
	dir := filepath.Dir(outPath)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return
	}
	tmp, err := os.CreateTemp(dir, ".last_scan.*.tmp")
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
	_ = os.Rename(tmpName, outPath)
}

// RunScheduledEvolutionIfDue checks 24H (`00:00 UTC`), 4H (`00/04/08/12/16/20 UTC`), and regime-shift/loss-streak
// triggers and dispatches causal WFO evolution without stalling the 1-second position guardian.
func (p *Pilot) RunScheduledEvolutionIfDue(
	nowMs int64,
	globalRegime string,
	volJump bool,
	slStreakJustLatched bool,
	async bool,
) (triggered bool, mode string) {
	if p.kc == nil || p.cfg == nil {
		return false, ""
	}

	p.evoMu.Lock()
	if p.evoInFlight {
		p.evoMu.Unlock()
		return false, ""
	}

	curDailySlot := nowMs / periodDayMs
	cur4hSlot := nowMs / period4hMs

	regimeFlipped := p.lastGlobalRegime != "" && globalRegime != "" && globalRegime != p.lastGlobalRegime
	if globalRegime != "" {
		p.lastGlobalRegime = globalRegime
	}

	var opts kernelclient.EvolveOptions
	var triggerReason string

	if p.cfg.Autonomous.AutoEvolveDaily && curDailySlot > p.lastEvoDailySlot {
		p.lastEvoDailySlot = curDailySlot
		p.lastEvo4hSlot = cur4hSlot
		mode = "daily_full"
		triggerReason = "24h_utc_boundary"
		opts = kernelclient.EvolveOptions{
			Days:        180,
			Challengers: 64,
			Promote:     true,
			Mode:        "daily_full",
			CutoffTsMs:  curDailySlot * periodDayMs,
		}
	} else if p.cfg.Autonomous.AutoEvolve4h && cur4hSlot > p.lastEvo4hSlot {
		p.lastEvo4hSlot = cur4hSlot
		mode = "rolling_4h"
		triggerReason = "4h_candle_close"
		opts = kernelclient.EvolveOptions{
			Days:        120,
			Challengers: 32,
			Promote:     true,
			Mode:        "rolling_4h",
			CutoffTsMs:  cur4hSlot * period4hMs,
		}
	} else if p.cfg.Autonomous.AutoEvolveRegimeShift &&
		(regimeFlipped || volJump || slStreakJustLatched) &&
		(p.lastRegimeShiftEvoMs == 0 || (nowMs-p.lastRegimeShiftEvoMs) >= regimeShiftEvoCooldownMs || slStreakJustLatched) {
		p.lastRegimeShiftEvoMs = nowMs
		mode = "regime_shift"
		switch {
		case slStreakJustLatched:
			triggerReason = "consecutive_2_sl_36h_review"
		case regimeFlipped:
			triggerReason = "global_regime_flip:" + globalRegime
		default:
			triggerReason = "market_volatility_jump"
		}
		opts = kernelclient.EvolveOptions{
			Days:        90,
			Challengers: 32,
			Promote:     true,
			Mode:        "regime_shift",
			CutoffTsMs:  nowMs,
		}
	}

	if mode == "" {
		p.evoMu.Unlock()
		return false, ""
	}
	p.evoInFlight = true
	p.evoMu.Unlock()

	runFn := func() {
		defer func() {
			p.evoMu.Lock()
			p.evoInFlight = false
			p.evoMu.Unlock()
		}()
		evoCtx, cancel := context.WithTimeout(context.Background(), 65*time.Second)
		defer cancel()

		rCtx, rCancel := context.WithTimeout(evoCtx, 3*time.Second)
		_ = p.kc.ReloadBars(rCtx)
		rCancel()

		res, err := p.kc.RunEvolveWithOpts(evoCtx, opts)
		ts := time.Now().UTC().UnixMilli()
		tsIso := time.UnixMilli(ts).UTC().Format("2006-01-02T15:04:05.000Z")
		if err != nil {
			log.Printf("[v9-sentinel] autonomous %s evolution (%s) warning: %v", mode, triggerReason, err)
			return
		}
		verdict, _ := res["verdict"].(string)
		promoted, _ := res["promoted"].(bool)
		log.Printf("[v9-sentinel] autonomous %s evolution complete (%s): verdict=%s promoted=%v", mode, triggerReason, verdict, promoted)
		if p.led != nil {
			_ = p.led.AppendWakeEvents([]contracts.WakeEvent{{
				TsMs:     ts,
				TsIso:    tsIso,
				Kind:     "AUTO_EVOLVE_COMPLETED",
				Priority: "NORMAL",
				Summary:  fmt.Sprintf("AUTO_EVOLVE_COMPLETED mode=%s reason=%s verdict=%s promoted=%v", mode, triggerReason, verdict, promoted),
			}})
		}
	}

	if async {
		go runFn()
	} else {
		runFn()
	}
	return true, mode
}

func dominantAlphaIndexFromMap(scores map[string]float64) int {
	names := []string{
		"INTRADAY_MOMENTUM",
		"PULLBACK_RECLAIM",
		"SQUEEZE_IGNITION",
		"TREND_CORE",
		"CLUSTER_RV",
	}
	bestIdx := 0
	bestAbs := -1.0
	for i, name := range names {
		if v, ok := scores[name]; ok && math.Abs(v) > bestAbs {
			bestAbs = math.Abs(v)
			bestIdx = i
		}
	}
	return bestIdx
}

// StepOnce executes one deterministic market-quote -> account-reconcile -> Rust-kernel-scan ->
// 1s position-guardian -> double-gated autonomous-entry -> evolution-schedule cycle.
func (p *Pilot) StepOnce(ctx context.Context, forceAccountSync bool) (*contracts.KernelScanResponse, error) {
	p.stepMu.Lock()
	defer p.stepMu.Unlock()

	nowUtc := time.Now().UTC()
	nowMs := nowUtc.UnixMilli()
	nowIso := nowUtc.Format("2006-01-02T15:04:05.000Z")

	p.refreshCachedBarMetricsLocked(nowMs)

	var mkt contracts.LiveMarketFile
	if p.feed != nil {
		mkt = p.feed.Snapshot()
	}
	if mkt.Quotes == nil {
		mkt.Quotes = map[string]contracts.LiveQuote{}
	}

	simMarketUpdated := false
	if p.isSimMode() {
		if diskMkt, modNano, ok := p.readLiveMarketFromDisk(); ok {
			if len(diskMkt.Quotes) > 0 {
				for k, q := range diskMkt.Quotes {
					mkt.Quotes[k] = q
				}
			}
			mkt.Intel = diskMkt.Intel
			mkt.UpdatedAtMs = diskMkt.UpdatedAtMs
			p.bootstrapSimIfNeeded(ctx, mkt.Quotes)

			if modNano != p.lastSimMarketModNano || diskMkt.UpdatedAtMs != p.lastSimMarketUpdatedMs {
				hasChangedAfterBoot := p.lastSimMarketModNano != 0 || p.lastSimMarketUpdatedMs != 0
				p.lastSimMarketModNano = modNano
				p.lastSimMarketUpdatedMs = diskMkt.UpdatedAtMs
				if hasChangedAfterBoot && p.okx != nil {
					for _, q := range diskMkt.Quotes {
						p.okx.SetSimQuote(q)
					}
					simMarketUpdated = true
				}
			}
		} else {
			p.bootstrapSimIfNeeded(ctx, mkt.Quotes)
		}
		p.backfillMissingQuotesLocked(mkt.Quotes)
	}

	anomalyTriggered, anomalyDesc, isVolJump := p.detectMarketAnomalyLocked(nowMs, mkt.Quotes)

	p.stateMu.RLock()
	cachedScan := p.latestScan
	acct := p.latestAccount
	positions := make([]contracts.TrackedPosition, len(p.latestPositions))
	copy(positions, p.latestPositions)
	lastSyncMs := p.lastAccountSyncMs
	p.stateMu.RUnlock()

	cadenceSec := p.PatrolCadenceSec(nowUtc)
	cadenceMs := int64(cadenceSec) * 1000
	curHourSlot := nowMs / period1hMs
	topOfHourDue := !IsUsRegularMarketOpen(nowUtc) && curHourSlot > p.lastOffHourSlot
	scheduledEntryScanDue := p.lastEntryScanMs == 0 || (nowMs-p.lastEntryScanMs) >= cadenceMs || topOfHourDue
	evoBoundaryDue := (nowMs/period4hMs) > p.lastEvo4hSlot || (nowMs/periodDayMs) > p.lastEvoDailySlot

	// Lightweight 2s flat-idle shortcut: when flat, no forced sync, no scheduled entry scan,
	// no 15m/ATR/L2 market anomaly, and no 4H/24H evolution boundary, return cached snapshot immediately.
	accountUnknown := lastSyncMs == 0 && p.writesEnabled()
	if len(positions) == 0 && !accountUnknown && !forceAccountSync && !simMarketUpdated && !scheduledEntryScanDue && !anomalyTriggered && !evoBoundaryDue && cachedScan != nil {
		return cachedScan, nil
	}

	triggerTag := "GUARDIAN_1S"
	switch {
	case forceAccountSync:
		triggerTag = "FORCED_SYNC"
	case anomalyTriggered:
		triggerTag = anomalyDesc
	case scheduledEntryScanDue:
		if IsUsRegularMarketOpen(nowUtc) {
			triggerTag = fmt.Sprintf("PATROL_US_OPEN_%dS", cadenceSec)
		} else {
			triggerTag = fmt.Sprintf("PATROL_OFF_HOURS_%dS", cadenceSec)
		}
	}

	syncIntervalMs := int64(10_000)
	if p.cfg != nil && p.cfg.Autonomous.AccountSyncIntervalMs > 0 {
		syncIntervalMs = int64(p.cfg.Autonomous.AccountSyncIntervalMs)
	}
	needSync := forceAccountSync || simMarketUpdated || lastSyncMs == 0 || nowMs < lastSyncMs || (nowMs-lastSyncMs) >= syncIntervalMs

	// Cached positions are still useful for exits, but cannot authorize new exposure.
	// Invalidate even a recent successful sync on any later failure. Only successful
	// reconciliation replaces the pause with the account's actual risk flags.
	invalidateAccount := func() {
		lastSyncMs = 0
		acct.PauseEntries = true
	}
	closedViaReconcile := false
	if needSync && p.okx != nil && p.led != nil && (p.isSimMode() || p.executionMode() != "paused" || forceAccountSync) {
		prevPosCount := len(positions)
		recAcct, recPos, recWakes, syncErr := p.syncAccountAndReconcile(ctx, mkt.Quotes)
		if syncErr == nil {
			acct = recAcct
			positions = recPos
			lastSyncMs = time.Now().UTC().UnixMilli()
			if len(recPos) < prevPosCount {
				closedViaReconcile = true
				p.lastPositionCloseAtMs = lastSyncMs
			}
			for _, w := range recWakes {
				if w.Kind == "POSITION_CLOSED" {
					closedViaReconcile = true
					p.lastPositionCloseAtMs = lastSyncMs
					if w.InstId != "" {
						p.entryInstCooldown[w.InstId] = lastSyncMs
					}
				}
			}
		} else {
			invalidateAccount()
			log.Print("[v9-sentinel] private account sync failed, entries paused while protecting cached positions")
			if loaded, lErr := p.led.LoadPositions(); lErr == nil {
				positions = loaded
			}
			applyLiveQuotesToPositions(positions, mkt.Quotes)
			p.led.RefreshSentinelFlags(&acct)
		}
	} else {
		if p.led != nil {
			if loaded, lErr := p.led.LoadPositions(); lErr == nil {
				positions = loaded
			}
			p.led.RefreshSentinelFlags(&acct)
		}
		applyLiveQuotesToPositions(positions, mkt.Quotes)
	}

	var pendingWakes []contracts.WakeEvent

	// Section 2.3 Circuit Breaker 1: TWR Drawdown >= 20.0% -> immediate 100% flatten-all + persistent manual confirmation latch!
	effDdPct := riskcheck.EffectiveTwrDdPct(acct)
	executedAnyTrade := false
	closedInstThisTick := map[string]bool{}

	if effDdPct >= 20.0 || (acct.Dd20FlattenPaused && len(positions) > 0) {
		if !acct.Dd20FlattenPaused && p.led != nil {
			_ = p.led.LatchDd20FlattenPaused(fmt.Sprintf("TWR drawdown %.2f%% >= 20.0%% redline", effDdPct))
		}
		acct.Dd20FlattenPaused = true
		acct.PauseEntries = true

		if nowMs-p.anomalyWakeCooldown["DD_20PCT_FLATTEN"] >= anomalyWakeCooldownMs {
			p.anomalyWakeCooldown["DD_20PCT_FLATTEN"] = nowMs
			pendingWakes = append(pendingWakes, contracts.WakeEvent{
				TsMs:     nowMs,
				TsIso:    nowIso,
				Kind:     "ANOMALY_P0",
				Priority: "CRITICAL",
				Summary:  fmt.Sprintf("ANOMALY_P0 DD_20PCT_EMERGENCY_FLATTEN twrDdPct=%.2f%% openPositions=%d; new entries latched until v9 resume --confirm-dd-reset", effDdPct, len(positions)),
			})
		}

		if !acct.KillSwitch && p.okx != nil && p.writesEnabled() {
			for _, pos := range positions {
				if pos.Contracts <= 0 || closedInstThisTick[pos.InstId] {
					continue
				}
				reason := fmt.Sprintf("DD_20PCT_EMERGENCY_FLATTEN: accountDdPct=%.2f%% >= 20.00%%", effDdPct)
				if p.led != nil {
					p.led.RecordPendingExitReason(pos.InstId, reason, "")
				}
				actCtx, cancel := context.WithTimeout(ctx, 14*time.Second)
				_, execErr := p.okx.CloseOrReducePosition(actCtx, pos.InstId, pos.Side, pos.Contracts)
				cancel()
				if execErr != nil {
					log.Printf("[v9-sentinel] DD_20PCT_EMERGENCY_FLATTEN close failed for %s: %v", pos.InstId, execErr)
					continue
				}
				closedInstThisTick[pos.InstId] = true
				p.lastPositionCloseAtMs = nowMs
				p.entryInstCooldown[pos.InstId] = nowMs
				executedAnyTrade = true
				pendingWakes = append(pendingWakes, contracts.WakeEvent{
					TsMs:     nowMs,
					TsIso:    nowIso,
					Kind:     "AUTO_EXIT_EXECUTED",
					Priority: "CRITICAL",
					InstId:   pos.InstId,
					Summary:  fmt.Sprintf("DD_20PCT_EMERGENCY_FLATTEN %s %s sz=%.6g (%s)", pos.InstId, strings.ToUpper(pos.Side), pos.Contracts, reason),
				})
			}
		}
	}

	// Section 2.3 Circuit Breaker 2: 2 consecutive stop-losses within 36h -> pause entries & trigger diagnostic review!
	slStreakJustLatched := false
	if (acct.ConsecutiveSl36h >= 2 || acct.SlStreakPaused) && !p.prevSlStreakPaused {
		slStreakJustLatched = true
		acct.SlStreakPaused = true
		acct.PauseEntries = true
		pendingWakes = append(pendingWakes, contracts.WakeEvent{
			TsMs:     nowMs,
			TsIso:    nowIso,
			Kind:     "ANOMALY_P0",
			Priority: "HIGH",
			Summary:  fmt.Sprintf("STOPLOSS_STREAK_36H_PAUSED consecutiveSl36h=%d; entries paused pending review / v9 resume --confirm-sl-review", acct.ConsecutiveSl36h),
		})
	}
	p.prevSlStreakPaused = acct.SlStreakPaused

	if p.kc == nil {
		if p.led != nil && len(pendingWakes) > 0 {
			_ = p.led.AppendWakeEvents(pendingWakes)
		}
		p.stateMu.Lock()
		p.latestAccount = acct
		p.latestPositions = positions
		p.lastAccountSyncMs = lastSyncMs
		p.stateMu.Unlock()
		return nil, fmt.Errorf("nil kernelclient in Pilot")
	}

	allowExtUs := true
	targetMargin := 95.0
	defaultRisk := contracts.PerpDefaultRiskPct
	if p.cfg != nil {
		allowExtUs = p.cfg.Trading.AllowExtendedHoursUs
		if p.cfg.Trading.TargetMarginUsd > 0 {
			targetMargin = p.cfg.Trading.TargetMarginUsd
		}
		if p.cfg.Trading.DefaultRiskPct > 0 {
			defaultRisk = p.cfg.Trading.DefaultRiskPct
		}
	}

	scanReq := contracts.KernelScanRequest{
		Cmd:                  "scan",
		NowMs:                nowMs,
		AllowExtendedHoursUs: allowExtUs,
		TargetMarginUsd:      targetMargin,
		DefaultRiskPct:       defaultRisk,
		Account:              acct,
		Positions:            positions,
		Quotes:               mkt.Quotes,
		Intel:                mkt.Intel,
	}

	scanCtx, scanCancel := context.WithTimeout(ctx, 3*time.Second)
	resp, err := p.kc.Scan(scanCtx, scanReq)
	scanCancel()
	if err != nil {
		if p.led != nil && len(pendingWakes) > 0 {
			_ = p.led.AppendWakeEvents(pendingWakes)
		}
		p.stateMu.Lock()
		p.latestAccount = acct
		p.latestPositions = positions
		p.lastAccountSyncMs = lastSyncMs
		p.stateMu.Unlock()
		return nil, err
	}

	// Verify cryptographic floors digest returned by Rust kernel.
	if !resp.FloorsOk || (resp.FloorsSha256 != "" && resp.FloorsSha256 != contracts.ExpectedFloorsSha256) {
		if nowMs-p.anomalyWakeCooldown["FLOORS_HASH"] >= anomalyWakeCooldownMs {
			p.anomalyWakeCooldown["FLOORS_HASH"] = nowMs
			pendingWakes = append(pendingWakes, contracts.WakeEvent{
				TsMs:     nowMs,
				TsIso:    nowIso,
				Kind:     "ANOMALY_P0",
				Priority: "CRITICAL",
				Summary:  fmt.Sprintf("ANOMALY_P0 FLOORS_INTEGRITY_FAILED ok=%v sha256=%s err=%s", resp.FloorsOk, resp.FloorsSha256, resp.Error),
			})
		}
		if p.led != nil && len(pendingWakes) > 0 {
			_ = p.led.AppendWakeEvents(pendingWakes)
		}
		p.stateMu.Lock()
		p.latestScan = resp
		p.latestAccount = acct
		p.latestPositions = positions
		p.lastAccountSyncMs = lastSyncMs
		p.stateMu.Unlock()
		return resp, fmt.Errorf("immutable floors verification failed: %s", resp.Error)
	}

	posByInst := make(map[string]*contracts.TrackedPosition, len(positions))
	for i := range positions {
		posByInst[positions[i].InstId] = &positions[i]
	}

	// 1-Second Autonomous Position Guardian (fail-open past PAUSE_ENTRIES, halted ONLY by KILL_SWITCH or paused mode).
	if acct.KillSwitch && len(resp.ExitActions) > 0 {
		if nowMs-p.anomalyWakeCooldown["KILL_SWITCH_ACTIVE"] >= anomalyWakeCooldownMs {
			p.anomalyWakeCooldown["KILL_SWITCH_ACTIVE"] = nowMs
			pendingWakes = append(pendingWakes, contracts.WakeEvent{
				TsMs:     nowMs,
				TsIso:    nowIso,
				Kind:     "ANOMALY_P0",
				Priority: "CRITICAL",
				Summary:  fmt.Sprintf("ANOMALY_P0 KILL_SWITCH active while %d exit actions pending; autonomous writes suppressed", len(resp.ExitActions)),
			})
		}
	} else if !acct.KillSwitch && p.okx != nil && p.writesEnabled() {
		for _, act := range resp.ExitActions {
			if closedInstThisTick[act.InstId] {
				continue
			}
			pos := posByInst[act.InstId]
			retryKey := act.InstId + ":" + act.Kind
			if lastErrMs, ok := p.errRetryCooldown[retryKey]; ok && (nowMs-lastErrMs) < actionErrRetryBackoffMs {
				continue
			}

			switch act.Kind {
			case "REPAIR_SL":
				if p.cfg != nil && !p.cfg.Autonomous.AutoRepairMissingSl {
					continue
				}
				if pos == nil || pos.Contracts <= 0 {
					continue
				}
				spec := getPilotSpec(pos.InstId)
				slPx := 0.0
				if act.TargetSlPx != nil && *act.TargetSlPx > 0 {
					slPx = *act.TargetSlPx
				} else if pos.CurrentSlPx > 0 {
					slPx = pos.CurrentSlPx
				} else {
					rDist := pos.InitialRiskDistPx
					if rDist <= 0 {
						rDist = pos.EntryPx * 0.025
					}
					if pos.Side == "long" {
						slPx = pos.EntryPx - rDist
					} else {
						slPx = pos.EntryPx + rDist
					}
				}
				slPx = roundToTick(slPx, spec.TickSz)
				if pos.MarkPx > 0 {
					if pos.Side == "long" && slPx >= pos.MarkPx-spec.TickSz {
						slPx = roundToTick(pos.MarkPx-3.0*spec.TickSz, spec.TickSz)
					} else if pos.Side == "short" && slPx <= pos.MarkPx+spec.TickSz {
						slPx = roundToTick(pos.MarkPx+3.0*spec.TickSz, spec.TickSz)
					}
				}
				if slPx <= 0 {
					continue
				}
				pre := riskcheck.PreCheckOrder(riskcheck.PreCheckRequest{
					Account:   acct,
					Positions: positions,
					Quote:     mkt.Quotes[pos.InstId],
					Order: contracts.OrderCheckPayload{
						Action: "REPAIR_SL",
						InstId: pos.InstId,
						Side:   pos.Side,
						SlPx:   slPx,
					},
					FloorsPath: p.floorsPath(),
				})
				if !pre.Allowed {
					continue
				}

				actCtx, cancel := context.WithTimeout(ctx, 14*time.Second)
				syncedIds, execErr := p.okx.SyncPositionSl(actCtx, pos.InstId, pos.Side, pos.SlAlgoIds, pos.Contracts, slPx)
				cancel()
				if execErr != nil {
					p.errRetryCooldown[retryKey] = nowMs
					log.Printf("[v9-sentinel] P0 REPAIR_SL failed for %s (%s sz=%.6g sl=%.6g): %v", pos.InstId, pos.Side, pos.Contracts, slPx, execErr)
					anomKey := "REPAIR_SL_FAIL:" + pos.InstId
					if nowMs-p.anomalyWakeCooldown[anomKey] >= anomalyWakeCooldownMs {
						p.anomalyWakeCooldown[anomKey] = nowMs
						pendingWakes = append(pendingWakes, contracts.WakeEvent{
							TsMs:     nowMs,
							TsIso:    nowIso,
							Kind:     "ANOMALY_P0",
							Priority: "CRITICAL",
							InstId:   pos.InstId,
							Summary:  fmt.Sprintf("ANOMALY_P0 REPAIR_SL failed on %s %s sz=%.6g sl=%.6g: %v", pos.InstId, strings.ToUpper(pos.Side), pos.Contracts, slPx, execErr),
						})
					}
					continue
				}
				primaryId := ""
				if len(syncedIds) > 0 {
					primaryId = syncedIds[0]
				}
				log.Printf("[v9-sentinel] P0 REPAIR_SL recovered %s %s sz=%.6g sl=%.6g algoIds=%v", pos.InstId, pos.Side, pos.Contracts, slPx, syncedIds)
				pos.CurrentSlPx = slPx
				pos.SlAlgoId = primaryId
				pos.SlAlgoIds = syncedIds
				pos.SlCoveredContracts = pos.Contracts
				if p.led != nil {
					_ = p.led.UpdatePositionSlMulti(pos.InstId, slPx, syncedIds, "P0_REPAIR_SL: "+act.Reason)
				}
				pendingWakes = append(pendingWakes, contracts.WakeEvent{
					TsMs:     nowMs,
					TsIso:    nowIso,
					Kind:     "AUTO_EXIT_EXECUTED",
					Priority: "HIGH",
					InstId:   pos.InstId,
					Summary:  fmt.Sprintf("REPAIR_SL executed %s %s sz=%.6g sl=%.6g children=%d (%s)", pos.InstId, strings.ToUpper(pos.Side), pos.Contracts, slPx, len(syncedIds), act.Reason),
				})
				executedAnyTrade = true

			case "MOVE_SL":
				isPreClose := strings.Contains(strings.ToUpper(act.Reason), "PRE_CLOSE")
				if p.cfg != nil {
					if isPreClose {
						if !p.cfg.Autonomous.AutoExecutePreCloseLock && !p.cfg.Autonomous.AutoExecuteSlRatchets {
							continue
						}
					} else if !p.cfg.Autonomous.AutoExecuteSlRatchets {
						continue
					}
				}
				if pos == nil || pos.Contracts <= 0 || act.TargetSlPx == nil || *act.TargetSlPx <= 0 {
					continue
				}
				spec := getPilotSpec(pos.InstId)
				newSl := roundToTick(*act.TargetSlPx, spec.TickSz)
				oldSl := pos.CurrentSlPx

				if pos.Side == "long" {
					if oldSl > 0 && newSl <= oldSl+0.5*spec.TickSz {
						continue
					}
					if pos.MarkPx > 0 && newSl >= pos.MarkPx-spec.TickSz {
						continue
					}
				} else {
					if oldSl > 0 && newSl >= oldSl-0.5*spec.TickSz {
						continue
					}
					if pos.MarkPx > 0 && newSl <= pos.MarkPx+spec.TickSz {
						continue
					}
				}

				pre := riskcheck.PreCheckOrder(riskcheck.PreCheckRequest{
					Account:   acct,
					Positions: positions,
					Quote:     mkt.Quotes[pos.InstId],
					Order: contracts.OrderCheckPayload{
						Action: "MOVE_SL",
						InstId: pos.InstId,
						Side:   pos.Side,
						SlPx:   newSl,
					},
					FloorsPath: p.floorsPath(),
				})
				if !pre.Allowed {
					continue
				}

				// Synchronously update ALL split-child SL algo orders via SyncPositionSl.
				actCtx, cancel := context.WithTimeout(ctx, 14*time.Second)
				syncedIds, execErr := p.okx.SyncPositionSl(actCtx, pos.InstId, pos.Side, pos.SlAlgoIds, pos.Contracts, newSl)
				cancel()
				if execErr != nil {
					p.errRetryCooldown[retryKey] = nowMs
					log.Printf("[v9-sentinel] MOVE_SL failed for %s (%.6g -> %.6g): %v", pos.InstId, oldSl, newSl, execErr)
					continue
				}
				log.Printf("[v9-sentinel] MOVE_SL %s %s %.6g -> %.6g algoIds=%v (%s)", pos.InstId, pos.Side, oldSl, newSl, syncedIds, act.Reason)
				pos.CurrentSlPx = newSl
				if len(syncedIds) > 0 {
					pos.SlAlgoId = syncedIds[0]
					pos.SlAlgoIds = syncedIds
				}
				pos.SlCoveredContracts = pos.Contracts
				if p.led != nil {
					_ = p.led.UpdatePositionSlMulti(pos.InstId, newSl, syncedIds, act.Reason)
				}
				pendingWakes = append(pendingWakes, contracts.WakeEvent{
					TsMs:     nowMs,
					TsIso:    nowIso,
					Kind:     "AUTO_EXIT_EXECUTED",
					Priority: "NORMAL",
					InstId:   pos.InstId,
					Summary:  fmt.Sprintf("MOVE_SL %s %s %.6g -> %.6g children=%d curR=%+.2fR mfeR=%+.2fR (%s)", pos.InstId, strings.ToUpper(pos.Side), oldSl, newSl, len(syncedIds), act.CurR, act.MfeR, act.Reason),
				})
				executedAnyTrade = true

			case "PARTIAL_CLOSE":
				// V10 Section 3.2: Partial profit taking (PARTIAL_CLOSE) is strictly prohibited;
				// 100% of winning contracts ride behind monotonic multi-child trailing SL ratchets.
				continue

			case "FULL_CLOSE":
				isEmergencyDd := strings.Contains(strings.ToUpper(act.Reason), "DD_20PCT")
				if !isEmergencyDd && p.cfg != nil && !p.cfg.Autonomous.AutoExecuteInvalidationCut {
					continue
				}
				if pos == nil || pos.Contracts <= 0 {
					continue
				}
				pre := riskcheck.PreCheckOrder(riskcheck.PreCheckRequest{
					Account:   acct,
					Positions: positions,
					Quote:     mkt.Quotes[pos.InstId],
					Order: contracts.OrderCheckPayload{
						Action:        "FULL_CLOSE",
						InstId:        pos.InstId,
						Side:          pos.Side,
						CloseFraction: 1.0,
					},
					FloorsPath: p.floorsPath(),
				})
				if !pre.Allowed {
					continue
				}
				if isEmergencyDd && p.led != nil && !acct.Dd20FlattenPaused {
					_ = p.led.LatchDd20FlattenPaused(act.Reason)
					acct.Dd20FlattenPaused = true
					acct.PauseEntries = true
				}
				if p.led != nil {
					p.led.RecordPendingExitReason(pos.InstId, act.Reason, "")
				}
				closeSz := pos.Contracts
				actCtx, cancel := context.WithTimeout(ctx, 14*time.Second)
				_, execErr := p.okx.CloseOrReducePosition(actCtx, pos.InstId, pos.Side, closeSz)
				cancel()
				if execErr != nil {
					p.errRetryCooldown[retryKey] = nowMs
					log.Printf("[v9-sentinel] FULL_CLOSE failed for %s (sz=%.6g): %v", pos.InstId, closeSz, execErr)
					continue
				}
				log.Printf("[v9-sentinel] FULL_CLOSE %s %s sz=%.6g curR=%+.2fR (%s)", pos.InstId, pos.Side, closeSz, act.CurR, act.Reason)
				closedInstThisTick[pos.InstId] = true
				p.lastPositionCloseAtMs = nowMs
				p.entryInstCooldown[pos.InstId] = nowMs
				pendingWakes = append(pendingWakes, contracts.WakeEvent{
					TsMs:     nowMs,
					TsIso:    nowIso,
					Kind:     "AUTO_EXIT_EXECUTED",
					Priority: "HIGH",
					InstId:   pos.InstId,
					Summary:  fmt.Sprintf("FULL_CLOSE %s %s sz=%.6g curR=%+.2fR mfeR=%+.2fR (%s)", pos.InstId, strings.ToUpper(pos.Side), closeSz, act.CurR, act.MfeR, act.Reason),
				})
				executedAnyTrade = true

			case "WAKE_AI":
				if nowMs-p.exitWakeCooldown[act.InstId] >= exitWakeCooldownMs {
					p.exitWakeCooldown[act.InstId] = nowMs
					pendingWakes = append(pendingWakes, contracts.WakeEvent{
						TsMs:     nowMs,
						TsIso:    nowIso,
						Kind:     "AI_EXIT_DECISION",
						Priority: "HIGH",
						InstId:   act.InstId,
						Summary:  fmt.Sprintf("AI_EXIT_DECISION %s %s curR=%+.2fR mfeR=%+.2fR: %s", act.InstId, strings.ToUpper(act.Side), act.CurR, act.MfeR, act.Reason),
					})
				}
			}
		}
	} else {
		for _, act := range resp.ExitActions {
			if act.Kind == "WAKE_AI" && nowMs-p.exitWakeCooldown[act.InstId] >= exitWakeCooldownMs {
				p.exitWakeCooldown[act.InstId] = nowMs
				pendingWakes = append(pendingWakes, contracts.WakeEvent{
					TsMs:     nowMs,
					TsIso:    nowIso,
					Kind:     "AI_EXIT_DECISION",
					Priority: "HIGH",
					InstId:   act.InstId,
					Summary:  fmt.Sprintf("AI_EXIT_DECISION %s %s curR=%+.2fR mfeR=%+.2fR: %s", act.InstId, strings.ToUpper(act.Side), act.CurR, act.MfeR, act.Reason),
				})
			}
		}
	}

	// Any trade can invalidate the last known margin, positions or outstanding orders.
	refreshAfterTrade := func() {
		postAcct, postPos, _, postErr := p.syncAccountAndReconcile(ctx, mkt.Quotes)
		if postErr != nil {
			invalidateAccount()
			log.Print("[v9-sentinel] post-trade account sync failed, entries paused until reconciliation")
			return
		}
		acct = postAcct
		positions = postPos
		lastSyncMs = time.Now().UTC().UnixMilli()
		postReq := scanReq
		postReq.NowMs = lastSyncMs
		postReq.Account = acct
		postReq.Positions = positions
		rescanCtx, rescanCancel := context.WithTimeout(ctx, 2*time.Second)
		defer rescanCancel()
		if postResp, rErr := p.kc.Scan(rescanCtx, postReq); rErr == nil && postResp != nil {
			resp = postResp
		}
	}
	if executedAnyTrade && p.okx != nil && p.led != nil {
		refreshAfterTrade()
	}

	// Update scheduled entry scan watermarks & persist state/v9/last_scan.json.
	entryScanFired := scheduledEntryScanDue || anomalyTriggered || forceAccountSync
	if entryScanFired {
		p.lastEntryScanMs = nowMs
		p.lastOffHourSlot = curHourSlot
		p.lastScanTrigger = triggerTag
		p.persistLastScan(resp, nowMs, nowIso, triggerTag, cadenceSec)
	}

	// Zero-Conversation Autonomous Entry Execution (Double Risk Gate: Rust CheckOrder + Go riskcheck.PreCheckOrder).
	effDdAfterExit := riskcheck.EffectiveTwrDdPct(acct)
	canAutoOpen := entryScanFired &&
		lastSyncMs > 0 &&
		p.writesEnabled() &&
		p.okx != nil &&
		p.led != nil &&
		p.cfg != nil &&
		p.cfg.Autonomous.AutoExecuteEntries &&
		!acct.KillSwitch &&
		!acct.PauseEntries &&
		!acct.Dd20FlattenPaused &&
		!acct.SlStreakPaused &&
		acct.ConsecutiveSl36h < 2 &&
		effDdAfterExit < 15.0 &&
		!closedViaReconcile &&
		len(closedInstThisTick) == 0 &&
		(p.lastPositionCloseAtMs == 0 || (nowMs-p.lastPositionCloseAtMs) >= postCloseEntrySettleMs)

	if canAutoOpen {
		heldSet := make(map[string]bool, len(positions))
		for _, pos := range positions {
			if pos.Contracts > 0 {
				heldSet[pos.InstId] = true
			}
		}

		for _, cand := range resp.Candidates {
			if !cand.Actionable || !cand.Sizing.Allowed {
				continue
			}
			if heldSet[cand.InstId] {
				continue
			}
			if lastEntryMs, seen := p.entryInstCooldown[cand.InstId]; seen && (nowMs-lastEntryMs) < perInstEntryCooldownMs {
				continue
			}

			// Refresh L2 orderbook before live entry (in sim mode use local live_market.json quote).
			candQuote := mkt.Quotes[cand.InstId]
			if !p.isSimMode() {
				bCtx, bCancel := context.WithTimeout(ctx, 4*time.Second)
				liveQ, bErr := p.okx.FetchOrderBook(bCtx, cand.InstId, 5)
				bCancel()
				if bErr != nil {
					continue
				}
				if liveQ.MarkPx <= 0 {
					liveQ.MarkPx = candQuote.MarkPx
				}
				if liveQ.LastPx <= 0 {
					liveQ.LastPx = candQuote.LastPx
				}
				if liveQ.Open24h <= 0 {
					liveQ.Open24h = candQuote.Open24h
				}
				if liveQ.FundingRate == 0 {
					liveQ.FundingRate = candQuote.FundingRate
				}
				if liveQ.MarkPx <= 0 && liveQ.Bid1 > 0 && liveQ.Ask1 > 0 {
					liveQ.MarkPx = 0.5 * (liveQ.Bid1 + liveQ.Ask1)
				}
				liveQ.InstId = cand.InstId
				candQuote = liveQ
				mkt.Quotes[cand.InstId] = candQuote
			}

			profile := strings.ToUpper(strings.TrimSpace(cand.SuggestedProfile))
			if profile == "" {
				profile = "RUNNER_PURE"
			}
			reqRiskPct := cand.Sizing.RiskPct
			if reqRiskPct <= 0 {
				reqRiskPct = defaultRisk
			}
			reqLever := cand.Sizing.Leverage
			if reqLever <= 0 && p.cfg.Trading.DefaultLeverage > 0 {
				reqLever = p.cfg.Trading.DefaultLeverage
			}

			orderPayload := contracts.OrderCheckPayload{
				Action:          "OPEN",
				InstId:          cand.InstId,
				Side:            cand.Side,
				LimitPx:         cand.Sizing.LimitPx,
				SlPx:            cand.Sizing.SlPx,
				TpPx:            cand.Sizing.TpPx,
				TargetMarginUsd: targetMargin,
				RiskPct:         reqRiskPct,
				MaxLever:        reqLever,
				IsAPlus:         cand.IsAPlus,
				Profile:         profile,
			}

			// Gate 1: Rust Kernel CheckOrder
			chkCtx, chkCancel := context.WithTimeout(ctx, 3*time.Second)
			chkResp, chkErr := p.kc.CheckOrder(chkCtx, contracts.KernelScanRequest{
				Cmd:                  "check_order",
				NowMs:                nowMs,
				AllowExtendedHoursUs: allowExtUs,
				TargetMarginUsd:      targetMargin,
				DefaultRiskPct:       reqRiskPct,
				Account:              acct,
				Positions:            positions,
				Quotes:               mkt.Quotes,
				Intel:                mkt.Intel,
				Order:                &orderPayload,
			})
			chkCancel()
			if chkErr != nil || chkResp == nil || !chkResp.Ok || !chkResp.FloorsOk || chkResp.OrderPlan == nil || !chkResp.OrderPlan.Allowed {
				continue
			}

			// Gate 2: Go Independent riskcheck.PreCheckOrder
			preRes := riskcheck.PreCheckOrder(riskcheck.PreCheckRequest{
				Account:    acct,
				Positions:  positions,
				Quote:      candQuote,
				Order:      orderPayload,
				KernelPlan: chkResp.OrderPlan,
				FloorsPath: p.floorsPath(),
			})
			if !preRes.Allowed {
				log.Printf("[v9-sentinel] Go PreCheckOrder blocked %s %s: [%s] %s", cand.InstId, cand.Side, preRes.BlockCode, preRes.BlockReason)
				continue
			}
			verifiedPlan := preRes.Plan

			genomeId := strings.TrimSpace(resp.ActiveGenomeId)
			if genomeId == "" {
				genomeId = "v10-active"
			}
			setupFam := strings.TrimSpace(cand.SetupFamily)
			if setupFam == "" {
				setupFam = "OPPORTUNITY"
			}
			entryReason := fmt.Sprintf("[%s] rdy=%.1f fc=%+.2f | %s", setupFam, cand.Readiness, cand.CompositeForecast, cand.Rationale)
			clOrdId := fmt.Sprintf("v10a%d", time.Now().UnixNano()/1e6)

			okxOpenSide := "buy"
			if strings.EqualFold(cand.Side, "short") {
				okxOpenSide = "sell"
			}
			_ = p.led.RecordOrderIntent(ledger.OrderIntentRecord{
				ClOrdId:         clOrdId,
				InstId:          cand.InstId,
				Sleeve:          "PERP",
				Side:            okxOpenSide,
				PosSide:         strings.ToLower(cand.Side),
				OrdType:         "limit",
				IntentClass:     "RISK_INCREASING",
				Action:          "OPEN_PERP",
				ReduceOnly:      false,
				Status:          "SUBMITTED",
				TargetContracts: verifiedPlan.Contracts,
				LimitTick:       verifiedPlan.LimitPx,
				StopTick:        verifiedPlan.SlPx,
				StopDistPx:      math.Abs(verifiedPlan.LimitPx - verifiedPlan.SlPx),
				StopDistPct:     verifiedPlan.StopDistPct,
				Leverage:        verifiedPlan.Leverage,
				MarginUsd:       verifiedPlan.MarginUsd,
				MaxRiskUsd:      verifiedPlan.RiskUsd,
				RiskPct:         verifiedPlan.RiskPct,
				GenomeId:        genomeId,
				Generation:      resp.ActiveGeneration,
				EntryReason:     entryReason,
				CreatedAtMs:     nowMs,
				UpdatedAtMs:     nowMs,
			})

			execCtx, execCancel := context.WithTimeout(okxexec.WithInstId(ctx, cand.InstId), 15*time.Second)
			receipt, openErr := p.okx.OpenPositionForInst(execCtx, cand.InstId, verifiedPlan, cand.Side, clOrdId)
			execCancel()
			if openErr != nil {
				_ = p.led.RecordOrderIntent(ledger.OrderIntentRecord{
					ClOrdId:     clOrdId,
					InstId:      cand.InstId,
					Sleeve:      "PERP",
					Side:        okxOpenSide,
					PosSide:     strings.ToLower(cand.Side),
					IntentClass: "RISK_INCREASING",
					Action:      "OPEN_PERP",
					Status:      "FAILED",
					GenomeId:    genomeId,
					EntryReason: entryReason,
					LastError:   openErr.Error(),
					UpdatedAtMs: time.Now().UTC().UnixMilli(),
				})
				// A timed-out submission may have filled. Reconcile before another attempt.
				invalidateAccount()
				log.Printf("[v9-sentinel] autonomous OPEN failed for %s %s: %v", cand.InstId, cand.Side, openErr)
				break
			}

			entryPx := receipt.FillPx
			if entryPx <= 0 {
				entryPx = verifiedPlan.LimitPx
			}
			qty := receipt.FillSz
			if qty <= 0 {
				qty = verifiedPlan.Contracts
			}
			algoIds := receipt.AlgoIds
			if len(algoIds) == 0 && receipt.AlgoId != "" {
				algoIds = []string{receipt.AlgoId}
			}
			slCov := 0.0
			if len(algoIds) > 0 {
				slCov = qty
			}
			initRiskDist := math.Abs(entryPx - verifiedPlan.SlPx)
			stopDistPct := verifiedPlan.StopDistPct
			if stopDistPct <= 0 && entryPx > 0 {
				stopDistPct = initRiskDist / entryPx
			}

			tracked := contracts.TrackedPosition{
				InstId:             cand.InstId,
				Side:               strings.ToLower(cand.Side),
				Contracts:          qty,
				EntryPx:            entryPx,
				MarkPx:             entryPx,
				MarginUsd:          verifiedPlan.MarginUsd,
				Leverage:           verifiedPlan.Leverage,
				EntryRiskPct:       verifiedPlan.RiskPct,
				StopDistPct:        stopDistPct,
				LiqPx:              verifiedPlan.LiqPx,
				CurrentSlPx:        verifiedPlan.SlPx,
				CurrentTpPx:        verifiedPlan.TpPx,
				InitialRiskDistPx:  initRiskDist,
				BestPx:             entryPx,
				WorstPx:            entryPx,
				SlCoveredContracts: slCov,
				SlAlgoId:           receipt.AlgoId,
				SlAlgoIds:          algoIds,
				OpenedAtMs:         time.Now().UTC().UnixMilli(),
				Profile:            profile,
				GenomeId:           genomeId,
				Generation:         resp.ActiveGeneration,
				SetupFamily:        setupFam,
				IsAPlus:            cand.IsAPlus,
				StallHoursLimit:    defaultStallHoursForProfile(profile),
				EntryReason:        entryReason,
			}
			recClOrdId := receipt.ClOrdId
			if recClOrdId == "" {
				recClOrdId = clOrdId
			}
			if regErr := p.led.RegisterOpenedPosition(tracked, recClOrdId, receipt.OrdId); regErr != nil {
				log.Printf("[v9-sentinel] warning RegisterOpenedPosition(%s): %v", cand.InstId, regErr)
			}
			p.entryInstCooldown[cand.InstId] = nowMs

			pendingWakes = append(pendingWakes, contracts.WakeEvent{
				TsMs:      nowMs,
				TsIso:     nowIso,
				Kind:      "AUTO_ENTRY_EXECUTED",
				Priority:  "HIGH",
				InstId:    cand.InstId,
				Readiness: cand.Readiness,
				Summary: fmt.Sprintf(
					"AUTO_ENTRY_EXECUTED %s %s qty=%.6g entry=%.6g sl=%.6g lev=%dx risk=%.2f%% genome=%s children=%d (%s)",
					cand.InstId, strings.ToUpper(cand.Side), qty, entryPx, verifiedPlan.SlPx, verifiedPlan.Leverage,
					verifiedPlan.RiskPct*100.0, genomeId, len(algoIds), entryReason,
				),
			})

			// Immediate post-entry reconciliation so positions.json, order_intents.json & journal/trades.md stay 100% consistent.
			positions = append(positions, tracked)
			refreshAfterTrade()
			// Open at most one position per patrol cycle so subsequent candidates re-price against live margin/risk.
			break
		}
	}

	// High-SNR Candidate Wake (keeps AI wake queue active for inspection/override).
	if !acct.KillSwitch && !acct.PauseEntries {
		wakeThresh := 68.0
		if p.cfg != nil && p.cfg.Trading.WakeReadinessThreshold > 0 {
			wakeThresh = p.cfg.Trading.WakeReadinessThreshold
		}
		heldSet := make(map[string]bool, len(positions))
		for _, pos := range positions {
			if pos.Contracts > 0 {
				heldSet[pos.InstId] = true
			}
		}
		for _, cand := range resp.Candidates {
			if !cand.Actionable || !cand.Sizing.Allowed || cand.Readiness < wakeThresh {
				continue
			}
			if heldSet[cand.InstId] {
				continue
			}
			dedupeKey := cand.InstId + ":" + strings.ToLower(cand.Side)
			if nowMs-p.candWakeCooldown[dedupeKey] < candidateWakeCooldownMs {
				continue
			}
			p.candWakeCooldown[dedupeKey] = nowMs
			prio := "NORMAL"
			if cand.Readiness >= 80.0 || cand.IsAPlus {
				prio = "HIGH"
			}
			pendingWakes = append(pendingWakes, contracts.WakeEvent{
				TsMs:      nowMs,
				TsIso:     nowIso,
				Kind:      "CANDIDATE_READY",
				Priority:  prio,
				InstId:    cand.InstId,
				Readiness: cand.Readiness,
				Summary: fmt.Sprintf(
					"CANDIDATE_READY %s %s readiness=%.1f forecast=%+.2f profile=%s sl=%.6g margin=$%.0f risk=%.2f%% (%s)",
					cand.InstId, strings.ToUpper(cand.Side), cand.Readiness, cand.CompositeForecast,
					cand.SuggestedProfile, cand.Sizing.SlPx, cand.Sizing.MarginUsd, cand.Sizing.RiskPct*100.0, cand.Rationale,
				),
			})
		}
	}

	if p.led != nil && len(pendingWakes) > 0 {
		_ = p.led.AppendWakeEvents(pendingWakes)
	}

	p.stateMu.Lock()
	p.latestScan = resp
	p.latestAccount = acct
	p.latestPositions = positions
	p.lastAccountSyncMs = lastSyncMs
	p.stateMu.Unlock()

	// Schedule autonomous 4H / 24H / regime-shift evolution asynchronously so 1s guardian never blocks.
	if !forceAccountSync {
		p.RunScheduledEvolutionIfDue(nowMs, resp.GlobalRegime, isVolJump, slStreakJustLatched, true)
	}

	return resp, nil
}
