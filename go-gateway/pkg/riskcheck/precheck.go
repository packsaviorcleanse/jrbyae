package riskcheck

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"math"
	"os"
	"strings"

	"aether-v9/pkg/contracts"
)

const (
	// SwapTakerFeePerSide is OKX Lv1 SWAP taker fee per side (0.05% per side, 0.10% round-trip).
	SwapTakerFeePerSide = 0.0005

	// StopSlippageBufferRate is the conservative adverse stop-loss fill slippage buffer (5 bps = 0.05%).
	StopSlippageBufferRate = 0.0005

	// MinTargetMarginWarnUsd ($55) triggers WideStopWarning only; never inflates risk or rejects valid trades.
	MinTargetMarginWarnUsd = 55.0

	// AvailMarginUtilizationCap reserves 5% of availUsdtUsd for fee/mark jitter.
	AvailMarginUtilizationCap = 0.95

	// MaxDdHeadroomCeilPct (19.6%) guards remaining headroom below the 20.0% MaxDD redline.
	MaxDdHeadroomCeilPct = 0.196

	// DdTier1RiskCapPct lowers single-trade equity risk ceiling to <= 2.0% when TwrDdPct >= 8.0%.
	DdTier1RiskCapPct = 0.020

	// DdTier2RiskCapPct halves single-trade equity risk ceiling to <= 1.0% when 12.0% <= TwrDdPct < 15.0% (A+ only).
	DdTier2RiskCapPct = 0.010

	// DdTier1MaxLeverage lowers max isolated leverage to <= 3x when TwrDdPct >= 8.0%.
	DdTier1MaxLeverage = 3

	MaxTotalSlots    = 6
	MaxCryptoSlots   = 2
	MaxUsEquitySlots = 4
	MaxMetalsSlots   = 2
)

type AssetGroup string

const (
	GroupCrypto   AssetGroup = "CRYPTO"
	GroupUsEquity AssetGroup = "US_EQUITY"
	GroupMetals   AssetGroup = "METALS"
)

type InstrumentSpec struct {
	Idx          int
	InstId       string
	Base         string
	Group        AssetGroup
	IsCryptoBeta bool
	CtVal        float64
	LotSz        float64
	MinSz        float64
	TickSz       float64
	MaxLever     int
}

var activeSwaps = [24]InstrumentSpec{
	{Idx: 0, InstId: "BTC-USDT-SWAP", Base: "BTC", Group: GroupCrypto, IsCryptoBeta: true, CtVal: 0.01, LotSz: 0.01, MinSz: 0.01, TickSz: 0.1, MaxLever: 5},
	{Idx: 1, InstId: "ETH-USDT-SWAP", Base: "ETH", Group: GroupCrypto, IsCryptoBeta: true, CtVal: 0.1, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 2, InstId: "SOL-USDT-SWAP", Base: "SOL", Group: GroupCrypto, IsCryptoBeta: true, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 3, InstId: "DOGE-USDT-SWAP", Base: "DOGE", Group: GroupCrypto, IsCryptoBeta: true, CtVal: 1000.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.00001, MaxLever: 5},
	{Idx: 4, InstId: "XAU-USDT-SWAP", Base: "XAU", Group: GroupMetals, IsCryptoBeta: false, CtVal: 0.001, LotSz: 1.0, MinSz: 1.0, TickSz: 0.1, MaxLever: 5},
	{Idx: 5, InstId: "XAG-USDT-SWAP", Base: "XAG", Group: GroupMetals, IsCryptoBeta: false, CtVal: 0.01, LotSz: 1.0, MinSz: 1.0, TickSz: 0.01, MaxLever: 5},
	{Idx: 6, InstId: "QQQ-USDT-SWAP", Base: "QQQ", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 7, InstId: "SPY-USDT-SWAP", Base: "SPY", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 8, InstId: "NVDA-USDT-SWAP", Base: "NVDA", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 9, InstId: "MU-USDT-SWAP", Base: "MU", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 10, InstId: "MSTR-USDT-SWAP", Base: "MSTR", Group: GroupUsEquity, IsCryptoBeta: true, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 11, InstId: "INTC-USDT-SWAP", Base: "INTC", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.1, MinSz: 0.1, TickSz: 0.01, MaxLever: 5},
	{Idx: 12, InstId: "AMD-USDT-SWAP", Base: "AMD", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 13, InstId: "GOOGL-USDT-SWAP", Base: "GOOGL", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 14, InstId: "TSLA-USDT-SWAP", Base: "TSLA", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 15, InstId: "MRVL-USDT-SWAP", Base: "MRVL", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 16, InstId: "AAPL-USDT-SWAP", Base: "AAPL", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 17, InstId: "TSM-USDT-SWAP", Base: "TSM", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 18, InstId: "ORCL-USDT-SWAP", Base: "ORCL", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 19, InstId: "AVGO-USDT-SWAP", Base: "AVGO", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 20, InstId: "META-USDT-SWAP", Base: "META", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 21, InstId: "AMZN-USDT-SWAP", Base: "AMZN", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 22, InstId: "MSFT-USDT-SWAP", Base: "MSFT", Group: GroupUsEquity, IsCryptoBeta: false, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
	{Idx: 23, InstId: "COIN-USDT-SWAP", Base: "COIN", Group: GroupUsEquity, IsCryptoBeta: true, CtVal: 1.0, LotSz: 0.01, MinSz: 0.01, TickSz: 0.01, MaxLever: 5},
}

// LookupInstrument resolves an exact InstId or Base ticker across the 24 whitelisted swaps.
func LookupInstrument(instId string) (InstrumentSpec, bool) {
	s := strings.ToUpper(strings.TrimSpace(instId))
	for _, sp := range activeSwaps {
		if sp.InstId == s || sp.Base == s {
			return sp, true
		}
	}
	return InstrumentSpec{}, false
}

// PortfolioRiskSnapshot mirrors Rust PortfolioRiskSnapshot across all V10 risk & margin dimensions.
type PortfolioRiskSnapshot struct {
	OpenRiskUsd        float64
	OpenRiskPct        float64
	MarkToSlRiskUsd    float64
	MarkToSlRiskPct    float64
	UsedMarginUsd      float64
	UsedMarginPct      float64
	CryptoBetaLongPct  float64
	CryptoBetaShortPct float64
	TotalSlots         int
	CryptoSlots        int
	UsEquitySlots      int
	MetalsSlots        int
	DdRiskMult         float64
	EffectiveDdPct     float64
}

// PreCheckRequest encapsulates all inputs needed by Go pre-order verification before any order is dispatched.
type PreCheckRequest struct {
	Account    contracts.AccountState
	Positions  []contracts.TrackedPosition
	Quote      contracts.LiveQuote
	Order      contracts.OrderCheckPayload
	KernelPlan *contracts.SizingPlan
	FloorsPath string
}

// PreCheckResult reports the pre-dispatch risk verdict, verified SizingPlan, and live portfolio metrics.
type PreCheckResult struct {
	Allowed     bool
	BlockCode   string
	BlockReason string
	Plan        contracts.SizingPlan
	Portfolio   PortfolioRiskSnapshot
}

func (r PreCheckResult) Err() error {
	if r.Allowed {
		return nil
	}
	return fmt.Errorf("BLOCKED [%s]: %s", r.BlockCode, r.BlockReason)
}

func isFinite(v float64) bool {
	return !math.IsNaN(v) && !math.IsInf(v, 0)
}

func stepScale(step float64) (float64, float64) {
	if !isFinite(step) || step <= 0 {
		return 1.0, 1.0
	}
	for d := 0; d <= 10; d++ {
		scale := math.Pow10(d)
		scaled := step * scale
		rounded := math.Round(scaled)
		if rounded > 0 && math.Abs(scaled-rounded) <= 1e-7 {
			return scale, rounded
		}
	}
	return 1e8, math.Max(1.0, step*1e8)
}

// FloorToStep rounds val strictly downward to an exact multiple of step.
func FloorToStep(val, step float64) float64 {
	if !isFinite(val) || val <= 0 || !isFinite(step) || step <= 0 {
		return 0
	}
	scale, stepInt := stepScale(step)
	q := (val * scale) / stepInt
	near := math.Round(q)
	var units float64
	if near >= 0 && math.Abs(q-near) <= 1e-10 {
		units = near
	} else {
		units = math.Floor(q)
	}
	if units <= 0 {
		return 0
	}
	return (units * stepInt) / scale
}

// CeilToStep rounds val strictly upward to an exact multiple of step.
func CeilToStep(val, step float64) float64 {
	if !isFinite(val) || val <= 0 || !isFinite(step) || step <= 0 {
		return 0
	}
	scale, stepInt := stepScale(step)
	q := (val * scale) / stepInt
	near := math.Round(q)
	var units float64
	if near >= 0 && math.Abs(q-near) <= 1e-10 {
		units = near
	} else {
		units = math.Ceil(q)
	}
	return (units * stepInt) / scale
}

// RoundTickNearest rounds px to the nearest multiple of tickSz.
func RoundTickNearest(px, tickSz float64) float64 {
	if !isFinite(px) || px <= 0 || !isFinite(tickSz) || tickSz <= 0 {
		return 0
	}
	scale, stepInt := stepScale(tickSz)
	units := math.Round((px * scale) / stepInt)
	return (units * stepInt) / scale
}

func parseSideSign(side string) (float64, string, bool) {
	switch strings.ToLower(strings.TrimSpace(side)) {
	case "long", "buy", "1", "+1":
		return 1.0, "long", true
	case "short", "sell", "-1":
		return -1.0, "short", true
	default:
		return 0, "", false
	}
}

func isCryptoBetaSymbol(instId string) bool {
	if sp, ok := LookupInstrument(instId); ok {
		return sp.IsCryptoBeta
	}
	s := strings.ToUpper(strings.TrimSpace(instId))
	return strings.HasPrefix(s, "BTC-") ||
		strings.HasPrefix(s, "ETH-") ||
		strings.HasPrefix(s, "SOL-") ||
		strings.HasPrefix(s, "DOGE-") ||
		strings.HasPrefix(s, "MSTR-") ||
		strings.HasPrefix(s, "COIN-")
}

// EffectiveTwrDdPct computes unitized TWR drawdown percentage (0..100) from AccountState, failing closed on NaN/negative values.
func EffectiveTwrDdPct(acct contracts.AccountState) float64 {
	if !isFinite(acct.TwrDdPct) || !isFinite(acct.UnitNav) || !isFinite(acct.PeakUnitNav) ||
		acct.TwrDdPct < 0 || acct.UnitNav < 0 || acct.PeakUnitNav < 0 {
		return math.Inf(1)
	}
	navDd := 0.0
	if acct.PeakUnitNav > 0 {
		if acct.UnitNav <= 0 {
			navDd = 100.0
		} else if acct.PeakUnitNav > acct.UnitNav {
			navDd = ((acct.PeakUnitNav - acct.UnitNav) / acct.PeakUnitNav) * 100.0
		}
	}
	if navDd > acct.TwrDdPct {
		return navDd
	}
	return acct.TwrDdPct
}

func computeDdMultiplier(acct contracts.AccountState) (float64, float64) {
	ddPct := EffectiveTwrDdPct(acct)
	if ddPct >= contracts.MaxDrawdownHaltPct ||
		acct.Dd20FlattenPaused ||
		ddPct >= contracts.DdTier3CloseOnlyPct ||
		acct.ConsecutiveSl36h >= 2 ||
		acct.SlStreakPaused {
		return 0.0, ddPct
	}
	if ddPct >= contracts.DdTier2APlusOnlyPct || acct.RecentLosses36h >= 2 {
		return 0.5, ddPct
	}
	return 1.0, ddPct
}

// EvaluateLiqSafety computes approximate isolated linear-swap liquidation price and liqSafetyRatio = liqDist / slDist.
func EvaluateLiqSafety(entryPx, slDistPx, sideSign float64, leverage int) (float64, float64) {
	if entryPx <= 0 || slDistPx <= 0 || leverage < 1 || sideSign == 0 {
		return 0, 0
	}
	lev := float64(leverage)
	mmr := contracts.DefaultMmrProxy
	cushion := math.Max(0, 1.0-lev*mmr)
	divisor := lev
	if sideSign < 0 {
		divisor = lev * (1.0 + mmr)
	}
	liqDistPct := cushion / divisor
	liqDistPx := entryPx * liqDistPct
	var liqPx float64
	if sideSign > 0 {
		liqPx = math.Max(0, entryPx-liqDistPx)
	} else {
		liqPx = entryPx + liqDistPx
	}
	return liqPx, liqDistPx / slDistPx
}

func marginLossWithinCap(roundedLimitPx, roundedSlPx, slDistPx, tickSz float64, leverage int) (float64, float64, bool) {
	if roundedLimitPx <= 0 || roundedSlPx <= 0 || slDistPx <= 0 || leverage <= 0 {
		return 0, 0, false
	}
	scale, stepInt := stepScale(tickSz)
	limitTicks := math.Round((roundedLimitPx * scale) / stepInt)
	distTicks := math.Round((slDistPx * scale) / stepInt)
	var (
		cleanStopDistPct float64
		nominalOk        bool
	)
	if limitTicks > 0 && distTicks > 0 && limitTicks < 1e15 && distTicks < 1e15 {
		lt := int64(limitTicks)
		dt := int64(distTicks)
		lev := int64(leverage)
		cleanStopDistPct = (distTicks * stepInt) / (limitTicks * stepInt)
		if math.Abs(contracts.MaxSingleMarginLossPct-0.20) < 1e-12 {
			nominalOk = dt*lev*5 <= lt
		} else {
			nominalOk = cleanStopDistPct*float64(leverage) <= contracts.MaxSingleMarginLossPct
		}
	} else {
		cleanStopDistPct = slDistPx / roundedLimitPx
		nominalOk = cleanStopDistPct*float64(leverage) <= contracts.MaxSingleMarginLossPct
	}
	effUnitLossPx := slDistPx + SwapTakerFeePerSide*(roundedLimitPx+roundedSlPx) + StopSlippageBufferRate*roundedSlPx
	effMarginLossPct := (effUnitLossPx / roundedLimitPx) * float64(leverage)
	effOk := effMarginLossPct <= contracts.MaxSingleMarginLossPct
	return cleanStopDistPct, effMarginLossPct, nominalOk && effOk
}

// VerifyImmutableFloorsFile verifies that scripts/immutable_floors.mjs matches ExpectedFloorsSha256 byte-for-byte.
func VerifyImmutableFloorsFile(floorsPath string) error {
	p := strings.TrimSpace(floorsPath)
	if p == "" {
		return errors.New("FLOORS_PATH_EMPTY: immutable_floors.mjs path is empty")
	}
	raw, err := os.ReadFile(p)
	if err != nil {
		return fmt.Errorf("FLOORS_READ_ERROR: %w", err)
	}
	sum := sha256.Sum256(raw)
	actual := hex.EncodeToString(sum[:])
	if actual != contracts.ExpectedFloorsSha256 {
		return fmt.Errorf("FLOORS_HASH_MISMATCH: actual %s != expected %s", actual, contracts.ExpectedFloorsSha256)
	}
	return nil
}

// ComputePortfolioRisk computes exact portfolio slots, open risk (BE+fees+slippage 100%-covered zeroing),
// mark-to-SL giveback exposure, total used isolated margin, and directional crypto-beta risk.
func ComputePortfolioRisk(acct contracts.AccountState, positions []contracts.TrackedPosition) PortfolioRiskSnapshot {
	ddMult, ddPct := computeDdMultiplier(acct)
	var (
		totalSlots         int
		cryptoSlots        int
		usEquitySlots      int
		metalsSlots        int
		openRiskUsd        float64
		markToSlRiskUsd    float64
		positionsMarginUsd float64
		cryptoBetaLongUsd  float64
		cryptoBetaShortUsd float64
		seenKnown          [24]bool
	)
	seenUnknown := map[string]bool{}

	for _, pos := range positions {
		if !isFinite(pos.Contracts) {
			openRiskUsd = math.Inf(1)
			markToSlRiskUsd = math.Inf(1)
			continue
		}
		if pos.Contracts <= 0 {
			continue
		}
		trimmed := strings.TrimSpace(pos.InstId)
		spec, hasSpec := LookupInstrument(trimmed)
		if hasSpec {
			if !seenKnown[spec.Idx] {
				seenKnown[spec.Idx] = true
				totalSlots++
				switch spec.Group {
				case GroupCrypto:
					cryptoSlots++
				case GroupUsEquity:
					usEquitySlots++
				case GroupMetals:
					metalsSlots++
				}
			}
		} else if trimmed != "" && !seenUnknown[trimmed] {
			seenUnknown[trimmed] = true
			totalSlots++
		}

		ctVal := 1.0
		if hasSpec {
			ctVal = spec.CtVal
		}
		entryPx := 0.0
		if isFinite(pos.EntryPx) && pos.EntryPx > 0 {
			entryPx = pos.EntryPx
		} else if isFinite(pos.MarkPx) && pos.MarkPx > 0 {
			entryPx = pos.MarkPx
		}
		markPx := entryPx
		if isFinite(pos.MarkPx) && pos.MarkPx > 0 {
			markPx = pos.MarkPx
		}

		sideSign, _, okSide := parseSideSign(pos.Side)
		if !okSide {
			sideSign = 1.0
		}

		entryNotional := entryPx * pos.Contracts * ctVal
		var effLev float64
		if pos.Leverage >= 1 && pos.Leverage <= contracts.MaxStandardLeverage {
			effLev = float64(pos.Leverage)
		} else if pos.Leverage > contracts.MaxStandardLeverage {
			effLev = float64(contracts.MaxStandardLeverage)
		} else {
			knownStopDistPx := 0.0
			if isFinite(pos.InitialRiskDistPx) && pos.InitialRiskDistPx > 0 {
				knownStopDistPx = pos.InitialRiskDistPx
			} else if isFinite(pos.CurrentSlPx) && pos.CurrentSlPx > 0 && entryPx > 0 && sideSign*(entryPx-pos.CurrentSlPx) > 0 {
				knownStopDistPx = math.Abs(entryPx - pos.CurrentSlPx)
			}
			if entryPx > 0 && knownStopDistPx > 0 {
				sdPct := knownStopDistPx / entryPx
				maxByMgn := contracts.MaxStandardLeverage
				if sdPct > 0 {
					m := int(math.Floor(contracts.MaxSingleMarginLossPct / sdPct))
					if m < 1 {
						m = 1
					}
					if m < maxByMgn {
						maxByMgn = m
					}
				}
				inferred := 1
				for lv := maxByMgn; lv >= 1; lv-- {
					_, ratio := EvaluateLiqSafety(entryPx, knownStopDistPx, sideSign, lv)
					if isFinite(ratio) && ratio >= contracts.MinLiqSafetyRatio {
						inferred = lv
						break
					}
				}
				effLev = float64(inferred)
			} else {
				effLev = float64(contracts.MaxStandardLeverage)
			}
		}
		calcMargin := entryNotional / effLev
		posMargin := calcMargin
		if isFinite(pos.MarginUsd) && pos.MarginUsd > posMargin {
			posMargin = pos.MarginUsd
		}
		positionsMarginUsd += posMargin

		slValid := isFinite(pos.CurrentSlPx) && pos.CurrentSlPx > 0
		fullCov := isFinite(pos.SlCoveredContracts) && (pos.SlCoveredContracts+1e-6 >= pos.Contracts)

		var unitBeBufferPx float64
		if slValid {
			unitBeBufferPx = SwapTakerFeePerSide*(entryPx+pos.CurrentSlPx) + StopSlippageBufferRate*pos.CurrentSlPx
		} else {
			unitBeBufferPx = SwapTakerFeePerSide * entryPx
		}
		signedSlVsEntry := -entryPx
		if slValid {
			signedSlVsEntry = sideSign * (pos.CurrentSlPx - entryPx)
		}
		isBeLocked := slValid && fullCov && (signedSlVsEntry >= unitBeBufferPx)

		var posRiskUsd float64
		if isBeLocked {
			posRiskUsd = 0
		} else if slValid {
			cov := 0.0
			if fullCov {
				cov = pos.Contracts
			} else if isFinite(pos.SlCoveredContracts) {
				cov = math.Max(0, math.Min(pos.Contracts, pos.SlCoveredContracts))
			}
			uncov := math.Max(0, pos.Contracts-cov)
			covUnitLossPx := math.Max(0, -signedSlVsEntry+unitBeBufferPx)
			covRisk := covUnitLossPx * cov * ctVal
			uncovRisk := 0.0
			if uncov > 0 {
				uncovRisk = (entryPx + SwapTakerFeePerSide*entryPx) * uncov * ctVal
			}
			posRiskUsd = covRisk + uncovRisk
		} else {
			posRiskUsd = (entryPx + SwapTakerFeePerSide*entryPx) * pos.Contracts * ctVal
		}

		var posMarkToSlUsd float64
		if slValid && fullCov {
			markDropPx := math.Max(0, sideSign*(markPx-pos.CurrentSlPx))
			exitCostPx := (SwapTakerFeePerSide + StopSlippageBufferRate) * pos.CurrentSlPx
			posMarkToSlUsd = (markDropPx + exitCostPx) * pos.Contracts * ctVal
		} else if slValid {
			cov := 0.0
			if isFinite(pos.SlCoveredContracts) {
				cov = math.Max(0, math.Min(pos.Contracts, pos.SlCoveredContracts))
			}
			uncov := math.Max(0, pos.Contracts-cov)
			markDropPx := math.Max(0, sideSign*(markPx-pos.CurrentSlPx))
			exitCostPx := (SwapTakerFeePerSide + StopSlippageBufferRate) * pos.CurrentSlPx
			posMarkToSlUsd = (markDropPx+exitCostPx)*cov*ctVal + markPx*(1.0+SwapTakerFeePerSide)*uncov*ctVal
		} else {
			posMarkToSlUsd = markPx * (1.0 + SwapTakerFeePerSide) * pos.Contracts * ctVal
		}

		openRiskUsd += posRiskUsd
		markToSlRiskUsd += posMarkToSlUsd

		isCb := isCryptoBetaSymbol(trimmed)
		if hasSpec {
			isCb = spec.IsCryptoBeta
		}
		if isCb {
			if sideSign > 0 {
				cryptoBetaLongUsd += posRiskUsd
			} else {
				cryptoBetaShortUsd += posRiskUsd
			}
		}
	}

	for _, sym := range acct.InFlightOpenSymbols {
		trimmed := strings.TrimSpace(sym)
		if trimmed == "" {
			continue
		}
		if spec, ok := LookupInstrument(trimmed); ok {
			if !seenKnown[spec.Idx] {
				seenKnown[spec.Idx] = true
				totalSlots++
				switch spec.Group {
				case GroupCrypto:
					cryptoSlots++
				case GroupUsEquity:
					usEquitySlots++
				case GroupMetals:
					metalsSlots++
				}
			}
		} else if !seenUnknown[trimmed] {
			seenUnknown[trimmed] = true
			totalSlots++
		}
	}

	usedMarginUsd := positionsMarginUsd
	if isFinite(acct.UsedMarginUsd) && acct.UsedMarginUsd > usedMarginUsd {
		usedMarginUsd = acct.UsedMarginUsd
	}

	var (
		openRiskPct        float64
		markToSlRiskPct    float64
		usedMarginPct      float64
		cryptoBetaLongPct  float64
		cryptoBetaShortPct float64
	)
	if isFinite(acct.TotalEqUsd) && acct.TotalEqUsd > 0 {
		openRiskPct = openRiskUsd / acct.TotalEqUsd
		markToSlRiskPct = markToSlRiskUsd / acct.TotalEqUsd
		usedMarginPct = usedMarginUsd / acct.TotalEqUsd
		cryptoBetaLongPct = cryptoBetaLongUsd / acct.TotalEqUsd
		cryptoBetaShortPct = cryptoBetaShortUsd / acct.TotalEqUsd
	} else {
		if openRiskUsd > 0 {
			openRiskPct = 1.0
		}
		if markToSlRiskUsd > 0 {
			markToSlRiskPct = 1.0
		}
		if usedMarginUsd > 0 {
			usedMarginPct = 1.0
		}
		if cryptoBetaLongUsd > 0 {
			cryptoBetaLongPct = 1.0
		}
		if cryptoBetaShortUsd > 0 {
			cryptoBetaShortPct = 1.0
		}
	}

	return PortfolioRiskSnapshot{
		OpenRiskUsd:        openRiskUsd,
		OpenRiskPct:        openRiskPct,
		MarkToSlRiskUsd:    markToSlRiskUsd,
		MarkToSlRiskPct:    markToSlRiskPct,
		UsedMarginUsd:      usedMarginUsd,
		UsedMarginPct:      usedMarginPct,
		CryptoBetaLongPct:  cryptoBetaLongPct,
		CryptoBetaShortPct: cryptoBetaShortPct,
		TotalSlots:         totalSlots,
		CryptoSlots:        cryptoSlots,
		UsEquitySlots:      usEquitySlots,
		MetalsSlots:        metalsSlots,
		DdRiskMult:         ddMult,
		EffectiveDdPct:     ddPct,
	}
}

func blockedPlan(
	code, reason string,
	limitPx, slPx float64,
	tpPx *float64,
	spreadBps, slippageBps float64,
	leverage int,
	liqPx, liqSafetyRatio, stopDistPct, marginLossPct float64,
) contracts.SizingPlan {
	return contracts.SizingPlan{
		Allowed:        false,
		BlockCode:      code,
		BlockReason:    reason,
		Leverage:       leverage,
		LimitPx:        limitPx,
		SlPx:           slPx,
		TpPx:           tpPx,
		LiqPx:          liqPx,
		LiqSafetyRatio: liqSafetyRatio,
		SpreadBps:      spreadBps,
		SlippageBps:    slippageBps,
		StopDistPct:    stopDistPct,
		MarginLossPct:  marginLossPct,
	}
}

// SolveEntrySizing solves discrete isolated perpetual sizing in Go with 100% parity to Rust solve_entry_sizing.
func SolveEntrySizing(
	instId string,
	side string,
	quote contracts.LiveQuote,
	desiredLimitPx float64,
	slPx float64,
	tpPx *float64,
	targetMarginUsd float64,
	riskPctCap float64,
	isAPlus bool,
	maxLeverReq int,
	acct contracts.AccountState,
	positions []contracts.TrackedPosition,
) contracts.SizingPlan {
	if acct.KillSwitch {
		return blockedPlan("KILL_SWITCH_ACTIVE", "Kill switch is active; all order writes are blocked.", 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
	}
	if acct.PauseEntries {
		return blockedPlan("ENTRIES_PAUSED", "New entries are paused (PAUSE_ENTRIES active).", 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
	}
	if !isFinite(acct.TotalEqUsd) || acct.TotalEqUsd <= 0 {
		return blockedPlan("INVALID_ACCOUNT_EQUITY", "Account totalEqUsd must be finite and positive.", 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
	}

	snap := ComputePortfolioRisk(acct, positions)
	ddPct := snap.EffectiveDdPct

	if acct.Dd20FlattenPaused || ddPct >= contracts.MaxDrawdownHaltPct {
		return blockedPlan(
			"DD_20PCT_FLATTEN_AND_PAUSE",
			fmt.Sprintf("TWR drawdown %.2f%% >= %.1f%% redline (dd20FlattenPaused=%v); all positions must flatten and new entries are latched paused until manual confirmation.", ddPct, contracts.MaxDrawdownHaltPct, acct.Dd20FlattenPaused),
			0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0,
		)
	}
	if ddPct >= contracts.DdTier3CloseOnlyPct {
		return blockedPlan(
			"DD_15PCT_CLOSE_ONLY",
			fmt.Sprintf("TWR drawdown %.2f%% >= %.1f%% close-only threshold; new entries are blocked while exits/tightening remain active.", ddPct, contracts.DdTier3CloseOnlyPct),
			0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0,
		)
	}
	if acct.SlStreakPaused || acct.ConsecutiveSl36h >= 2 {
		return blockedPlan(
			"STOPLOSS_STREAK_36H_PAUSED",
			fmt.Sprintf("2 consecutive stop-losses within 36h (consecutiveSl36h=%d, slStreakPaused=%v); new entries are paused until review.", acct.ConsecutiveSl36h, acct.SlStreakPaused),
			0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0,
		)
	}
	if ddPct >= contracts.DdTier2APlusOnlyPct && !isAPlus {
		return blockedPlan(
			"DD_12PCT_APLUS_ONLY",
			fmt.Sprintf("TWR drawdown %.2f%% >= %.1f%% pre-brake threshold; non-A+ entries are blocked (only A+ setups permitted at halved risk).", ddPct, contracts.DdTier2APlusOnlyPct),
			0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0,
		)
	}
	if snap.DdRiskMult <= 0 {
		return blockedPlan("DD_20PCT_FLATTEN_AND_PAUSE", "Portfolio drawdown risk multiplier is 0.0; new entries are halted.", 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
	}

	if !isFinite(acct.AvailUsdtUsd) || acct.AvailUsdtUsd <= 0 {
		return blockedPlan("INSUFFICIENT_AVAILABLE_MARGIN", "Account availUsdtUsd must be finite and positive.", 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
	}

	spec, okSpec := LookupInstrument(instId)
	if !okSpec || spec.CtVal <= 0 || spec.LotSz <= 0 || spec.MinSz <= 0 || spec.TickSz <= 0 {
		return blockedPlan(
			"NOT_WHITELISTED",
			fmt.Sprintf("Instrument %q is outside the 24 whitelisted GLOBAL_1X_SWAPS.", instId),
			0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0,
		)
	}

	sideSign, _, okSide := parseSideSign(side)
	if !okSide {
		return blockedPlan("INVALID_SIDE", fmt.Sprintf("Invalid side %q: expected long or short.", side), 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
	}

	for _, p := range positions {
		if isFinite(p.Contracts) && p.Contracts > 0 {
			if strings.TrimSpace(p.InstId) == spec.InstId {
				return blockedPlan("ALREADY_HOLDING_SYMBOL", fmt.Sprintf("Already holding an open position on %s.", spec.InstId), 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
			}
			if sp2, ok2 := LookupInstrument(p.InstId); ok2 && sp2.InstId == spec.InstId {
				return blockedPlan("ALREADY_HOLDING_SYMBOL", fmt.Sprintf("Already holding an open position on %s.", spec.InstId), 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
			}
		}
	}
	for _, sym := range acct.InFlightOpenSymbols {
		t := strings.TrimSpace(sym)
		if t == spec.InstId {
			return blockedPlan("IN_FLIGHT_ORDER_EXISTS", fmt.Sprintf("An in-flight open order already exists for %s.", spec.InstId), 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
		}
		if sp2, ok2 := LookupInstrument(t); ok2 && sp2.InstId == spec.InstId {
			return blockedPlan("IN_FLIGHT_ORDER_EXISTS", fmt.Sprintf("An in-flight open order already exists for %s.", spec.InstId), 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
		}
	}

	if snap.TotalSlots >= MaxTotalSlots {
		return blockedPlan("MAX_TOTAL_SLOTS_REACHED", fmt.Sprintf("Total active slots (%d/%d) reached maximum.", snap.TotalSlots, MaxTotalSlots), 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
	}
	switch spec.Group {
	case GroupCrypto:
		if snap.CryptoSlots >= MaxCryptoSlots {
			return blockedPlan("MAX_CRYPTO_SLOTS_REACHED", fmt.Sprintf("Crypto slots (%d/%d) reached maximum.", snap.CryptoSlots, MaxCryptoSlots), 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
		}
	case GroupUsEquity:
		if snap.UsEquitySlots >= MaxUsEquitySlots {
			return blockedPlan("MAX_US_EQUITY_SLOTS_REACHED", fmt.Sprintf("US Equity slots (%d/%d) reached maximum.", snap.UsEquitySlots, MaxUsEquitySlots), 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
		}
	case GroupMetals:
		if snap.MetalsSlots >= MaxMetalsSlots {
			return blockedPlan("MAX_METALS_SLOTS_REACHED", fmt.Sprintf("Metals slots (%d/%d) reached maximum.", snap.MetalsSlots, MaxMetalsSlots), 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
		}
	}

	if !isFinite(quote.Bid1) || !isFinite(quote.Ask1) || quote.Bid1 <= 0 || quote.Ask1 < quote.Bid1 {
		return blockedPlan("INVALID_QUOTE", fmt.Sprintf("Valid two-sided quote required for %s (bid1=%v, ask1=%v).", spec.InstId, quote.Bid1, quote.Ask1), 0, slPx, tpPx, 0, 0, 0, 0, 0, 0, 0)
	}
	mid0 := 0.5 * (quote.Bid1 + quote.Ask1)
	spreadBps := ((quote.Ask1 - quote.Bid1) / mid0) * 10_000.0
	if spreadBps > contracts.MaxNewOrderSpreadBps+1e-9 {
		return blockedPlan("MAX_SPREAD_EXCEEDED", fmt.Sprintf("Top-of-book spread %.2f bps > %.1f bps cap.", spreadBps, contracts.MaxNewOrderSpreadBps), 0, slPx, tpPx, spreadBps, 0, 0, 0, 0, 0, 0)
	}

	var rawLimitPx float64
	if desiredLimitPx == 0 {
		if sideSign > 0 {
			rawLimitPx = quote.Ask1
		} else {
			rawLimitPx = quote.Bid1
		}
	} else if isFinite(desiredLimitPx) && desiredLimitPx > 0 {
		rawLimitPx = desiredLimitPx
	} else {
		return blockedPlan("INVALID_LIMIT_PRICE", "Desired limitPx must be finite and positive.", 0, slPx, tpPx, spreadBps, 0, 0, 0, 0, 0, 0)
	}

	var roundedLimitPx float64
	if sideSign > 0 {
		roundedLimitPx = FloorToStep(rawLimitPx, spec.TickSz)
	} else {
		roundedLimitPx = CeilToStep(rawLimitPx, spec.TickSz)
	}
	if roundedLimitPx <= 0 {
		return blockedPlan("INVALID_LIMIT_PRICE", "Tick-rounded limitPx is non-positive.", 0, slPx, tpPx, spreadBps, 0, 0, 0, 0, 0, 0)
	}

	slippageBps := sideSign * ((roundedLimitPx - mid0) / mid0) * 10_000.0
	if slippageBps > contracts.MaxNewOrderSlippageBps+1e-9 {
		return blockedPlan("MAX_SLIPPAGE_EXCEEDED", fmt.Sprintf("Arrival slippage %.2f bps from mid0 (%v) > %.1f bps cap.", slippageBps, mid0, contracts.MaxNewOrderSlippageBps), roundedLimitPx, slPx, tpPx, spreadBps, slippageBps, 0, 0, 0, 0, 0)
	}

	// Step 1: Structural Stop-Loss Validation & Stop Distance
	if !isFinite(slPx) || slPx <= 0 {
		return blockedPlan("INVALID_STOP_LOSS", "Stop-loss slPx must be finite and positive.", roundedLimitPx, slPx, tpPx, spreadBps, slippageBps, 0, 0, 0, 0, 0)
	}
	roundedSlPx := RoundTickNearest(slPx, spec.TickSz)
	tScale, tStepInt := stepScale(spec.TickSz)
	limitTicks := math.Round((roundedLimitPx * tScale) / tStepInt)
	slTicks := math.Round((roundedSlPx * tScale) / tStepInt)
	signedDistTicks := sideSign * (limitTicks - slTicks)
	slDistPx := (signedDistTicks * tStepInt) / tScale

	if roundedSlPx <= 0 || signedDistTicks <= 0 || slDistPx <= 0 {
		return blockedPlan("INVALID_STOP_LOSS", fmt.Sprintf("Stop-loss (%v) must sit strictly on the protective side of limitPx (%v).", roundedSlPx, roundedLimitPx), roundedLimitPx, roundedSlPx, tpPx, spreadBps, slippageBps, 0, 0, 0, 0, 0)
	}
	if isFinite(quote.MarkPx) && quote.MarkPx > 0 && sideSign*(quote.MarkPx-roundedSlPx) <= 0 {
		return blockedPlan("STOP_ALREADY_TRIGGERED_AT_MARK", fmt.Sprintf("Stop-loss (%v) would trigger immediately against current markPx (%v).", roundedSlPx, quote.MarkPx), roundedLimitPx, roundedSlPx, tpPx, spreadBps, slippageBps, 0, 0, 0, slDistPx/roundedLimitPx, 0)
	}

	var roundedTpPx *float64
	if tpPx != nil && *tpPx != 0 {
		if !isFinite(*tpPx) || *tpPx <= 0 {
			return blockedPlan("INVALID_TAKE_PROFIT", "Take-profit tpPx must be finite and positive.", roundedLimitPx, roundedSlPx, tpPx, spreadBps, slippageBps, 0, 0, 0, slDistPx/roundedLimitPx, 0)
		}
		rtp := RoundTickNearest(*tpPx, spec.TickSz)
		if sideSign*(rtp-roundedLimitPx) <= 0 {
			return blockedPlan("INVALID_TAKE_PROFIT", fmt.Sprintf("Take-profit (%v) must sit strictly on the profitable side of limitPx (%v).", rtp, roundedLimitPx), roundedLimitPx, roundedSlPx, &rtp, spreadBps, slippageBps, 0, 0, 0, slDistPx/roundedLimitPx, 0)
		}
		roundedTpPx = &rtp
	}

	stopDistPct1x, marginLoss1x, ok1x := marginLossWithinCap(roundedLimitPx, roundedSlPx, slDistPx, spec.TickSz, 1)
	if !ok1x {
		liq1x, ratio1x := EvaluateLiqSafety(roundedLimitPx, slDistPx, sideSign, 1)
		return blockedPlan(
			"MARGIN_LOSS_CAP_EXCEEDED",
			fmt.Sprintf("Stop distance %.2f%% exceeds %.1f%% per-trade isolated margin loss ceiling even at 1x leverage.", stopDistPct1x*100.0, contracts.MaxSingleMarginLossPct*100.0),
			roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, 0, liq1x, ratio1x, stopDistPct1x, marginLoss1x,
		)
	}

	// Step 2: Equity Risk Budget -> Target Notional (Strictly Floored to LotSz)
	if !isFinite(targetMarginUsd) || targetMarginUsd < 0 {
		return blockedPlan("INVALID_TARGET_MARGIN", "targetMarginUsd must be finite and >= 0.", roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, 0, 0, 0, stopDistPct1x, 0)
	}
	if !isFinite(riskPctCap) || riskPctCap < 0 || (riskPctCap == 0 && targetMarginUsd <= 0) {
		return blockedPlan("INVALID_RISK_BUDGET", "riskPct must be positive (or targetMarginUsd > 0).", roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, 0, 0, 0, stopDistPct1x, 0)
	}

	tierSingleTradeCap := contracts.PerpRoutineCapPct
	if ddPct >= contracts.DdTier1Pct {
		tierSingleTradeCap = DdTier1RiskCapPct
	} else if isAPlus {
		tierSingleTradeCap = contracts.PerpAPlusCapPct
	}
	reqRiskPct := riskPctCap
	if reqRiskPct <= 0 {
		reqRiskPct = contracts.PerpDefaultRiskPct
	}
	tradeRiskCapPct := math.Min(reqRiskPct, tierSingleTradeCap) * snap.DdRiskMult
	if ddPct >= contracts.DdTier2APlusOnlyPct && tradeRiskCapPct > DdTier2RiskCapPct {
		tradeRiskCapPct = DdTier2RiskCapPct
	}

	unitNotionalUsd := roundedLimitPx * spec.CtVal
	unitFeeUsd := SwapTakerFeePerSide * (roundedLimitPx + roundedSlPx) * spec.CtVal
	unitSlipUsd := StopSlippageBufferRate * roundedSlPx * spec.CtVal
	unitRiskUsd := slDistPx*spec.CtVal + unitFeeUsd + unitSlipUsd

	step2RiskUsd := tradeRiskCapPct * acct.TotalEqUsd
	step2FlooredContracts := FloorToStep(step2RiskUsd/unitRiskUsd, spec.LotSz)

	// Step 3: Pick Highest Valid Integer Leverage in 1..=effMaxLever satisfying stopDistPct * L <= 20% AND liqSafetyRatio >= 2.2
	reqLev := maxLeverReq
	if reqLev <= 0 {
		reqLev = contracts.MaxStandardLeverage
	}
	ddMaxLev := contracts.MaxStandardLeverage
	if ddPct >= contracts.DdTier1Pct {
		ddMaxLev = DdTier1MaxLeverage
	}
	capLev := reqLev
	if spec.MaxLever < capLev {
		capLev = spec.MaxLever
	}
	if contracts.MaxStandardLeverage < capLev {
		capLev = contracts.MaxStandardLeverage
	}
	if ddMaxLev < capLev {
		capLev = ddMaxLev
	}
	if capLev < 1 {
		capLev = 1
	}

	var (
		chosenLev           int
		chosenLiqPx         float64
		chosenLiqRatio      float64
		chosenStopDistPct   = stopDistPct1x
		chosenMarginLossPct = marginLoss1x
	)
	for lev := capLev; lev >= 1; lev-- {
		sdPct, mlPct, mlOk := marginLossWithinCap(roundedLimitPx, roundedSlPx, slDistPx, spec.TickSz, lev)
		liqPx, ratio := EvaluateLiqSafety(roundedLimitPx, slDistPx, sideSign, lev)
		chosenLiqPx = liqPx
		chosenLiqRatio = ratio
		chosenStopDistPct = sdPct
		chosenMarginLossPct = mlPct
		if mlOk && isFinite(ratio) && ratio >= contracts.MinLiqSafetyRatio {
			chosenLev = lev
			break
		}
	}
	if chosenLev == 0 {
		return blockedPlan(
			"NO_SAFE_LEVERAGE",
			fmt.Sprintf("Stop width %.2f%% fails liqSafetyRatio >= %.1f or 20%% margin loss cap even at 1x isolated leverage (ratio=%.2f).", stopDistPct1x*100.0, contracts.MinLiqSafetyRatio, chosenLiqRatio),
			roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, 0, chosenLiqPx, chosenLiqRatio, chosenStopDistPct, chosenMarginLossPct,
		)
	}

	// Portfolio Ceilings (cap contracts downward ONLY when binding; NEVER scale up!)
	if snap.OpenRiskPct >= contracts.MaxTotalOpenRiskPct {
		return blockedPlan(
			"MAX_TOTAL_OPEN_RISK_EXCEEDED",
			fmt.Sprintf("Portfolio open risk %.2f%% is already at/above %.1f%% ceiling.", snap.OpenRiskPct*100.0, contracts.MaxTotalOpenRiskPct*100.0),
			roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, chosenLev, chosenLiqPx, chosenLiqRatio, chosenStopDistPct, chosenMarginLossPct,
		)
	}
	remTotalRiskPct := math.Max(0, contracts.MaxTotalOpenRiskPct-snap.OpenRiskPct)

	curDdFrac := math.Max(0, math.Min(1.0, ddPct/100.0))
	remDdOpenPct := MaxDdHeadroomCeilPct - curDdFrac - snap.OpenRiskPct
	remDdTwrPct := 0.0
	if 1.0-curDdFrac > 1e-9 {
		remDdTwrPct = ((MaxDdHeadroomCeilPct - curDdFrac) / (1.0 - curDdFrac)) - snap.MarkToSlRiskPct
	}
	remDdHeadroomPct := math.Min(remDdOpenPct, remDdTwrPct)
	if remDdHeadroomPct <= 0 {
		return blockedPlan(
			"MAX_DD_HEADROOM_EXCEEDED",
			fmt.Sprintf("Remaining drawdown headroom exhausted (current DD %.2f%%, open risk %.2f%%, mark-to-SL %.2f%% >= %.1f%% MaxDD guard).", ddPct, snap.OpenRiskPct*100.0, snap.MarkToSlRiskPct*100.0, MaxDdHeadroomCeilPct*100.0),
			roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, chosenLev, chosenLiqPx, chosenLiqRatio, chosenStopDistPct, chosenMarginLossPct,
		)
	}

	curSameSideBetaPct := snap.CryptoBetaLongPct
	if sideSign < 0 {
		curSameSideBetaPct = snap.CryptoBetaShortPct
	}
	if spec.IsCryptoBeta && curSameSideBetaPct >= contracts.MaxCryptoBetaSameSidePct {
		return blockedPlan(
			"CRYPTO_BETA_CAP_EXCEEDED",
			fmt.Sprintf("Same-side CRYPTO_BETA open risk %.2f%% is already at/above %.1f%% ceiling.", curSameSideBetaPct*100.0, contracts.MaxCryptoBetaSameSidePct*100.0),
			roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, chosenLev, chosenLiqPx, chosenLiqRatio, chosenStopDistPct, chosenMarginLossPct,
		)
	}
	remBetaRiskPct := math.Inf(1)
	if spec.IsCryptoBeta {
		remBetaRiskPct = math.Max(0, contracts.MaxCryptoBetaSameSidePct-curSameSideBetaPct)
	}

	maxTotalMarginUsd := contracts.MaxTotalMarginPct * acct.TotalEqUsd
	if snap.UsedMarginUsd >= maxTotalMarginUsd {
		return blockedPlan(
			"MAX_TOTAL_MARGIN_EXCEEDED",
			fmt.Sprintf("Existing used margin $%.2f (%.1f%%) is already at/above %.1f%% total margin ceiling.", snap.UsedMarginUsd, snap.UsedMarginPct*100.0, contracts.MaxTotalMarginPct*100.0),
			roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, chosenLev, chosenLiqPx, chosenLiqRatio, chosenStopDistPct, chosenMarginLossPct,
		)
	}
	remTotalMarginUsd := math.Max(0, maxTotalMarginUsd-snap.UsedMarginUsd)

	levF := float64(chosenLev)
	unitMarginUsd := unitNotionalUsd / levF
	availMarginCapUsd := acct.AvailUsdtUsd * AvailMarginUtilizationCap

	portfolioRiskBudgetUsd := math.Min(remTotalRiskPct, math.Min(remDdHeadroomPct, remBetaRiskPct)) * acct.TotalEqUsd
	qtyByPortfolioRisk := portfolioRiskBudgetUsd / unitRiskUsd
	qtyByTotalMargin := remTotalMarginUsd / unitMarginUsd
	qtyByAvailMargin := availMarginCapUsd / unitMarginUsd

	rawContracts := math.Min(step2FlooredContracts, math.Min(qtyByPortfolioRisk, math.Min(qtyByTotalMargin, qtyByAvailMargin)))

	lotScale, lotStepInt := stepScale(spec.LotSz)
	flooredContracts := FloorToStep(rawContracts, spec.LotSz)
	lotUnits := int64(math.Round((flooredContracts * lotScale) / lotStepInt))

	curOpenRiskUsd := snap.OpenRiskUsd
	curSameSideBetaUsd := curSameSideBetaPct * acct.TotalEqUsd

	for lotUnits > 0 {
		c := (float64(lotUnits) * lotStepInt) / lotScale
		nUsd := c * unitNotionalUsd
		mUsd := nUsd / levF
		rUsd := c * unitRiskUsd
		rPct := rUsd / acct.TotalEqUsd
		nomLossPct := (c * slDistPx * spec.CtVal) / acct.TotalEqUsd

		entryFeeUsd := SwapTakerFeePerSide * nUsd
		markAdverseUsd := 0.0
		if isFinite(quote.MarkPx) && quote.MarkPx > 0 {
			markAdverseUsd = math.Max(0, sideSign*(roundedLimitPx-quote.MarkPx)) * c * spec.CtVal
		}
		postEqUsd := math.Max(1e-9, acct.TotalEqUsd-entryFeeUsd-markAdverseUsd)

		overTradeRisk := rPct > tradeRiskCapPct || nomLossPct > tradeRiskCapPct
		overMarginLoss := mUsd <= 0 || (rUsd/mUsd) > contracts.MaxSingleMarginLossPct
		overTotalRisk := (curOpenRiskUsd+rUsd)/postEqUsd > contracts.MaxTotalOpenRiskPct
		overDdHeadroom := (curDdFrac+(curOpenRiskUsd+rUsd)/postEqUsd > MaxDdHeadroomCeilPct) ||
			(curDdFrac+(1.0-curDdFrac)*(snap.MarkToSlRiskPct+rUsd/postEqUsd) > MaxDdHeadroomCeilPct)
		overBetaRisk := spec.IsCryptoBeta && ((curSameSideBetaUsd+rUsd)/postEqUsd > contracts.MaxCryptoBetaSameSidePct)
		overTotalMargin := (snap.UsedMarginUsd+mUsd)/postEqUsd > contracts.MaxTotalMarginPct
		overAvail := mUsd > availMarginCapUsd

		if !overTradeRisk && !overMarginLoss && !overTotalRisk && !overDdHeadroom && !overBetaRisk && !overTotalMargin && !overAvail {
			break
		}
		lotUnits--
	}

	contractsQty := 0.0
	if lotUnits > 0 {
		contractsQty = (float64(lotUnits) * lotStepInt) / lotScale
	}
	if contractsQty+1e-12 < spec.MinSz || lotUnits <= 0 {
		minNotionalUsd := spec.MinSz * unitNotionalUsd
		minRiskUsd := spec.MinSz * unitRiskUsd
		minMarginUsd := minNotionalUsd / levF
		minFeeUsd := SwapTakerFeePerSide * minNotionalUsd
		minMarkAdvUsd := 0.0
		if isFinite(quote.MarkPx) && quote.MarkPx > 0 {
			minMarkAdvUsd = math.Max(0, sideSign*(roundedLimitPx-quote.MarkPx)) * spec.MinSz * spec.CtVal
		}
		postMinEqUsd := math.Max(1e-9, acct.TotalEqUsd-minFeeUsd-minMarkAdvUsd)
		minRiskPct := minRiskUsd / postMinEqUsd

		if (curOpenRiskUsd+minRiskUsd)/postMinEqUsd > contracts.MaxTotalOpenRiskPct {
			return blockedPlan("MAX_TOTAL_OPEN_RISK_EXCEEDED", fmt.Sprintf("Minimum size (%v %s) requires %.2f%% risk, exceeding %.1f%% total open risk cap.", spec.MinSz, spec.InstId, minRiskPct*100.0, contracts.MaxTotalOpenRiskPct*100.0), roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, chosenLev, chosenLiqPx, chosenLiqRatio, chosenStopDistPct, chosenMarginLossPct)
		}
		if (curDdFrac+(curOpenRiskUsd+minRiskUsd)/postMinEqUsd > MaxDdHeadroomCeilPct) ||
			(curDdFrac+(1.0-curDdFrac)*(snap.MarkToSlRiskPct+minRiskPct) > MaxDdHeadroomCeilPct) {
			return blockedPlan("MAX_DD_HEADROOM_EXCEEDED", fmt.Sprintf("Minimum size (%v %s) requires %.2f%% risk, piercing %.1f%% MaxDD headroom guard.", spec.MinSz, spec.InstId, minRiskPct*100.0, MaxDdHeadroomCeilPct*100.0), roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, chosenLev, chosenLiqPx, chosenLiqRatio, chosenStopDistPct, chosenMarginLossPct)
		}
		if spec.IsCryptoBeta && (curSameSideBetaUsd+minRiskUsd)/postMinEqUsd > contracts.MaxCryptoBetaSameSidePct {
			return blockedPlan("CRYPTO_BETA_CAP_EXCEEDED", fmt.Sprintf("Minimum size (%v %s) requires %.2f%% risk, exceeding %.1f%% same-side CRYPTO_BETA cap.", spec.MinSz, spec.InstId, minRiskPct*100.0, contracts.MaxCryptoBetaSameSidePct*100.0), roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, chosenLev, chosenLiqPx, chosenLiqRatio, chosenStopDistPct, chosenMarginLossPct)
		}
		if (snap.UsedMarginUsd+minMarginUsd)/postMinEqUsd > contracts.MaxTotalMarginPct {
			return blockedPlan("MAX_TOTAL_MARGIN_EXCEEDED", fmt.Sprintf("Minimum size (%v %s) requires $%.2f margin, exceeding %.1f%% total margin cap.", spec.MinSz, spec.InstId, minMarginUsd, contracts.MaxTotalMarginPct*100.0), roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, chosenLev, chosenLiqPx, chosenLiqRatio, chosenStopDistPct, chosenMarginLossPct)
		}
		if minMarginUsd > availMarginCapUsd {
			return blockedPlan("INSUFFICIENT_AVAILABLE_MARGIN", fmt.Sprintf("Minimum size (%v %s) requires $%.2f margin > $%.2f spendable USDT cap.", spec.MinSz, spec.InstId, minMarginUsd, availMarginCapUsd), roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, chosenLev, chosenLiqPx, chosenLiqRatio, chosenStopDistPct, chosenMarginLossPct)
		}
		return blockedPlan("BELOW_MIN_SIZE", fmt.Sprintf("Discrete floored contracts (%v) < exchange minSz (%v) for %s.", contractsQty, spec.MinSz, spec.InstId), roundedLimitPx, roundedSlPx, roundedTpPx, spreadBps, slippageBps, chosenLev, chosenLiqPx, chosenLiqRatio, chosenStopDistPct, chosenMarginLossPct)
	}

	notionalUsd := contractsQty * unitNotionalUsd
	marginUsd := notionalUsd / levF
	riskUsd := contractsQty * unitRiskUsd
	riskPct := riskUsd / acct.TotalEqUsd

	// Step 4: $55-$120+ is soft expectation ONLY
	wideStopWarning := marginUsd < MinTargetMarginWarnUsd

	return contracts.SizingPlan{
		Allowed:         true,
		Contracts:       contractsQty,
		Leverage:        chosenLev,
		LimitPx:         roundedLimitPx,
		SlPx:            roundedSlPx,
		TpPx:            roundedTpPx,
		NotionalUsd:     notionalUsd,
		MarginUsd:       marginUsd,
		RiskUsd:         riskUsd,
		RiskPct:         riskPct,
		StopDistPct:     chosenStopDistPct,
		MarginLossPct:   chosenMarginLossPct,
		LiqPx:           chosenLiqPx,
		LiqSafetyRatio:  chosenLiqRatio,
		SpreadBps:       spreadBps,
		SlippageBps:     slippageBps,
		WideStopWarning: wideStopWarning,
	}
}

// ValidateRiskReducingAction validates fail-open exits (CLOSE / FULL_CLOSE / MOVE_SL / REPAIR_SL)
// while enforcing KILL_SWITCH, monotonic SL tightening, and V10's prohibition on partial position reductions.
func ValidateRiskReducingAction(
	action string,
	acct contracts.AccountState,
	pos *contracts.TrackedPosition,
	newSlPx float64,
	closeFraction float64,
) error {
	if acct.KillSwitch {
		return errors.New("KILL_SWITCH_ACTIVE: all exchange writes are blocked while killSwitch is active")
	}

	act := strings.ToUpper(strings.TrimSpace(action))
	switch act {
	case "CLOSE", "FULL_CLOSE", "CLOSE_PERP":
		if pos == nil || !isFinite(pos.Contracts) || pos.Contracts <= 0 {
			return errors.New("NO_OPEN_POSITION: cannot close without a verified open position")
		}
		if !isFinite(closeFraction) || closeFraction < 0 || closeFraction > 1.0+1e-9 {
			return fmt.Errorf("INVALID_CLOSE_FRACTION: closeFraction (%v) must be 1.0 (or 0.0 omitted default)", closeFraction)
		}
		if closeFraction > 0 && closeFraction < 1.0-1e-9 {
			return fmt.Errorf("PARTIAL_CLOSE_PROHIBITED: V10 Section 3.2 prohibits midway partial position reductions (closeFraction=%v); only 100%% FULL_CLOSE is permitted", closeFraction)
		}
		return nil

	case "REDUCE", "PARTIAL_CLOSE", "REDUCE_PERP":
		return fmt.Errorf("PARTIAL_CLOSE_PROHIBITED: V10 Section 3.2 prohibits midway partial position reductions (action=%q, closeFraction=%v); only 100%% FULL_CLOSE is permitted", action, closeFraction)

	case "MOVE_SL":
		if pos == nil || !isFinite(pos.Contracts) || pos.Contracts <= 0 {
			return errors.New("NO_OPEN_POSITION: cannot move SL without a verified open position")
		}
		if !isFinite(newSlPx) || newSlPx <= 0 {
			return errors.New("INVALID_SL_PX: newSlPx must be finite and positive for MOVE_SL")
		}
		sideSign, sideName, okSide := parseSideSign(pos.Side)
		if !okSide {
			return fmt.Errorf("INVALID_POSITION_SIDE: %q", pos.Side)
		}
		if isFinite(pos.MarkPx) && pos.MarkPx > 0 && sideSign*(pos.MarkPx-newSlPx) <= 0 {
			return fmt.Errorf("STOP_ALREADY_TRIGGERED_AT_MARK: target SL (%v) must sit strictly on the protective side of markPx (%v) for %s %s", newSlPx, pos.MarkPx, sideName, pos.InstId)
		}
		if isFinite(pos.CurrentSlPx) && pos.CurrentSlPx > 0 {
			if sideSign*(newSlPx-pos.CurrentSlPx) < 0 {
				return fmt.Errorf("SL_RELAXATION_BLOCKED: cannot relax %s SL on %s from %v to %v", sideName, pos.InstId, pos.CurrentSlPx, newSlPx)
			}
		} else {
			refPx := 0.0
			if isFinite(pos.EntryPx) && pos.EntryPx > 0 {
				refPx = pos.EntryPx
			} else if isFinite(pos.MarkPx) && pos.MarkPx > 0 {
				refPx = pos.MarkPx
			}
			if isFinite(pos.EntryPx) && pos.EntryPx > 0 && isFinite(pos.InitialRiskDistPx) && pos.InitialRiskDistPx > 0 {
				initSl := pos.EntryPx - sideSign*pos.InitialRiskDistPx
				if initSl > 0 && sideSign*(newSlPx-initSl) < -1e-9 {
					return fmt.Errorf("SL_RELAXATION_BLOCKED: MOVE_SL target (%v) on %s is wider than initial structural SL (%v)", newSlPx, pos.InstId, initSl)
				}
			}
			if refPx > 0 {
				slDistPx := sideSign * (refPx - newSlPx)
				if slDistPx > 0 {
					lev := 1
					if pos.Leverage >= 1 {
						lev = pos.Leverage
						if lev > contracts.MaxStandardLeverage {
							lev = contracts.MaxStandardLeverage
						}
					}
					tickSz := 0.01
					if sp, ok := LookupInstrument(pos.InstId); ok && sp.TickSz > 0 {
						tickSz = sp.TickSz
					}
					_, mlPct, mlOk := marginLossWithinCap(refPx, newSlPx, slDistPx, tickSz, lev)
					if !mlOk {
						return fmt.Errorf("MARGIN_LOSS_CAP_EXCEEDED: MOVE_SL without prior SL on %s implies %.2f%% margin loss at %dx (> %.1f%% cap)", pos.InstId, mlPct*100.0, lev, contracts.MaxSingleMarginLossPct*100.0)
					}
					_, ratio := EvaluateLiqSafety(refPx, slDistPx, sideSign, lev)
					if !isFinite(ratio) || ratio < contracts.MinLiqSafetyRatio {
						return fmt.Errorf("NO_SAFE_LEVERAGE: MOVE_SL without prior SL on %s has liqSafetyRatio %.2f < %.1f at %dx", pos.InstId, ratio, contracts.MinLiqSafetyRatio, lev)
					}
				}
			}
		}
		return nil

	case "REPAIR_SL":
		if pos == nil || !isFinite(pos.Contracts) || pos.Contracts <= 0 {
			return errors.New("NO_OPEN_POSITION: cannot repair SL without a verified open position")
		}
		if !isFinite(newSlPx) || newSlPx <= 0 {
			return errors.New("INVALID_SL_PX: newSlPx must be finite and positive for REPAIR_SL")
		}
		sideSign, sideName, okSide := parseSideSign(pos.Side)
		if !okSide {
			return fmt.Errorf("INVALID_POSITION_SIDE: %q", pos.Side)
		}
		if isFinite(pos.MarkPx) && pos.MarkPx > 0 && sideSign*(pos.MarkPx-newSlPx) <= 0 {
			return fmt.Errorf("STOP_ALREADY_TRIGGERED_AT_MARK: REPAIR_SL target (%v) must sit strictly on the protective side of markPx (%v) for %s %s", newSlPx, pos.MarkPx, sideName, pos.InstId)
		}
		alreadyCovered := isFinite(pos.CurrentSlPx) && pos.CurrentSlPx > 0 &&
			isFinite(pos.SlCoveredContracts) && (pos.SlCoveredContracts+1e-6 >= pos.Contracts)
		if alreadyCovered && sideSign*(newSlPx-pos.CurrentSlPx) < 0 {
			return fmt.Errorf("SL_RELAXATION_BLOCKED: position %s already has full SL coverage at %v; cannot relax to %v", pos.InstId, pos.CurrentSlPx, newSlPx)
		}
		refEntry := 0.0
		if isFinite(pos.EntryPx) && pos.EntryPx > 0 {
			refEntry = pos.EntryPx
		} else if isFinite(pos.MarkPx) && pos.MarkPx > 0 {
			refEntry = pos.MarkPx
		}
		if refEntry > 0 {
			lev := contracts.MaxStandardLeverage
			if pos.Leverage >= 1 && pos.Leverage <= contracts.MaxStandardLeverage {
				lev = pos.Leverage
			}
			liqPx, _ := EvaluateLiqSafety(refEntry, math.Max(1e-8, refEntry*0.01), sideSign, lev)
			markIsSolvent := !isFinite(pos.MarkPx) || pos.MarkPx <= 0 || sideSign*(pos.MarkPx-liqPx) > 0
			if liqPx > 0 && markIsSolvent && sideSign*(newSlPx-liqPx) <= 0 {
				return fmt.Errorf("SL_PAST_LIQUIDATION_PRICE: REPAIR_SL target (%v) on %s sits at or beyond isolated liquidation price (%.4f) at %dx", newSlPx, pos.InstId, liqPx, lev)
			}
		}
		return nil

	default:
		return fmt.Errorf("NOT_RISK_REDUCING_ACTION: action %q is not a valid risk-reducing action", action)
	}
}

func auditProposedKernelPlan(
	spec InstrumentSpec,
	sideSign float64,
	quote contracts.LiveQuote,
	acct contracts.AccountState,
	snap PortfolioRiskSnapshot,
	isAPlus bool,
	reqRiskPct float64,
	maxLeverReq int,
	kp contracts.SizingPlan,
) (string, string) {
	if !kp.Allowed {
		if kp.BlockCode != "" {
			return kp.BlockCode, kp.BlockReason
		}
		return "KERNEL_PLAN_REJECTED", kp.BlockReason
	}
	if !isFinite(kp.Contracts) || kp.Contracts+1e-12 < spec.MinSz {
		return "BELOW_MIN_SIZE", fmt.Sprintf("Kernel plan contracts (%v) < exchange minSz (%v).", kp.Contracts, spec.MinSz)
	}
	floored := FloorToStep(kp.Contracts, spec.LotSz)
	if math.Abs(kp.Contracts-floored) > 1e-8 {
		return "INVALID_CONTRACT_LOT", fmt.Sprintf("Kernel plan contracts (%v) is not an exact multiple of lotSz (%v).", kp.Contracts, spec.LotSz)
	}
	if !isFinite(kp.LimitPx) || kp.LimitPx <= 0 || !isFinite(kp.SlPx) || kp.SlPx <= 0 {
		return "INVALID_PRICE_IN_PLAN", "Kernel plan limitPx and slPx must be finite and positive."
	}

	ddPct := snap.EffectiveDdPct
	ddMaxLev := contracts.MaxStandardLeverage
	if ddPct >= contracts.DdTier1Pct {
		ddMaxLev = DdTier1MaxLeverage
	}
	effMaxLev := contracts.MaxStandardLeverage
	if maxLeverReq > 0 && maxLeverReq < effMaxLev {
		effMaxLev = maxLeverReq
	}
	if spec.MaxLever < effMaxLev {
		effMaxLev = spec.MaxLever
	}
	if ddMaxLev < effMaxLev {
		effMaxLev = ddMaxLev
	}
	if kp.Leverage < 1 || kp.Leverage > effMaxLev {
		return "LEVERAGE_CAP_EXCEEDED", fmt.Sprintf("Kernel plan leverage %dx outside allowed [1x..%dx] range.", kp.Leverage, effMaxLev)
	}

	slDistPx := sideSign * (kp.LimitPx - kp.SlPx)
	if slDistPx <= 0 {
		return "INVALID_STOP_LOSS", "Kernel plan slPx is not on the protective side of limitPx."
	}
	_, mlPct, mlOk := marginLossWithinCap(kp.LimitPx, kp.SlPx, slDistPx, spec.TickSz, kp.Leverage)
	if !mlOk {
		return "MARGIN_LOSS_CAP_EXCEEDED", fmt.Sprintf("Kernel plan per-trade margin loss %.2f%% exceeds %.1f%% cap.", mlPct*100.0, contracts.MaxSingleMarginLossPct*100.0)
	}
	_, liqRatio := EvaluateLiqSafety(kp.LimitPx, slDistPx, sideSign, kp.Leverage)
	if !isFinite(liqRatio) || liqRatio < contracts.MinLiqSafetyRatio {
		return "NO_SAFE_LEVERAGE", fmt.Sprintf("Kernel plan liqSafetyRatio %.2f < %.1f minimum.", liqRatio, contracts.MinLiqSafetyRatio)
	}

	// Active single-trade equity risk ceiling for current DD tier (never double-halve an already-sized KernelPlan.RiskPct!)
	tierCap := contracts.PerpRoutineCapPct
	if ddPct >= contracts.DdTier1Pct {
		tierCap = DdTier1RiskCapPct
	} else if isAPlus {
		tierCap = contracts.PerpAPlusCapPct
	}
	activeTierCeiling := tierCap * snap.DdRiskMult
	if ddPct >= contracts.DdTier2APlusOnlyPct && activeTierCeiling > DdTier2RiskCapPct {
		activeTierCeiling = DdTier2RiskCapPct
	}

	tradeRiskCap := activeTierCeiling
	if reqRiskPct > 0 && math.Abs(reqRiskPct-kp.RiskPct) > 1e-5 {
		// Caller passed a distinct raw pre-brake riskPct request (not a copy of post-brake kp.RiskPct):
		// apply ddRiskMult once and cap by activeTierCeiling.
		reqScaled := math.Min(reqRiskPct, tierCap) * snap.DdRiskMult
		if reqScaled < tradeRiskCap {
			tradeRiskCap = reqScaled
		}
	}

	unitNotional := kp.LimitPx * spec.CtVal
	unitRisk := slDistPx*spec.CtVal + SwapTakerFeePerSide*(kp.LimitPx+kp.SlPx)*spec.CtVal + StopSlippageBufferRate*kp.SlPx*spec.CtVal
	nUsd := kp.Contracts * unitNotional
	rUsd := kp.Contracts * unitRisk
	rPct := rUsd / acct.TotalEqUsd
	nomPct := (kp.Contracts * slDistPx * spec.CtVal) / acct.TotalEqUsd
	mUsd := nUsd / float64(kp.Leverage)

	entryFeeUsd := SwapTakerFeePerSide * nUsd
	markAdverseUsd := 0.0
	if isFinite(quote.MarkPx) && quote.MarkPx > 0 {
		markAdverseUsd = math.Max(0, sideSign*(kp.LimitPx-quote.MarkPx)) * kp.Contracts * spec.CtVal
	}
	postEqUsd := math.Max(1e-9, acct.TotalEqUsd-entryFeeUsd-markAdverseUsd)

	if rPct > tradeRiskCap+1e-12 || nomPct > tradeRiskCap+1e-12 {
		return "SINGLE_TRADE_RISK_EXCEEDED", fmt.Sprintf("Kernel plan equity risk %.2f%% exceeds %.2f%% ceiling.", rPct*100.0, tradeRiskCap*100.0)
	}
	if (snap.OpenRiskUsd+rUsd)/postEqUsd > contracts.MaxTotalOpenRiskPct+1e-12 {
		return "MAX_TOTAL_OPEN_RISK_EXCEEDED", fmt.Sprintf("Total open risk %.2f%% exceeds %.1f%% ceiling.", ((snap.OpenRiskUsd+rUsd)/postEqUsd)*100.0, contracts.MaxTotalOpenRiskPct*100.0)
	}
	curDdFrac := math.Max(0, math.Min(1.0, ddPct/100.0))
	if curDdFrac+(snap.OpenRiskUsd+rUsd)/postEqUsd > MaxDdHeadroomCeilPct+1e-12 ||
		curDdFrac+(1.0-curDdFrac)*(snap.MarkToSlRiskPct+rUsd/postEqUsd) > MaxDdHeadroomCeilPct+1e-12 {
		return "MAX_DD_HEADROOM_EXCEEDED", "Kernel plan pierces 19.6% MaxDD simultaneous stop-out headroom guard."
	}
	curSameSideUsd := snap.CryptoBetaLongPct * acct.TotalEqUsd
	if sideSign < 0 {
		curSameSideUsd = snap.CryptoBetaShortPct * acct.TotalEqUsd
	}
	if spec.IsCryptoBeta && (curSameSideUsd+rUsd)/postEqUsd > contracts.MaxCryptoBetaSameSidePct+1e-12 {
		return "CRYPTO_BETA_CAP_EXCEEDED", fmt.Sprintf("Same-side CRYPTO_BETA risk %.2f%% exceeds %.1f%% ceiling.", ((curSameSideUsd+rUsd)/postEqUsd)*100.0, contracts.MaxCryptoBetaSameSidePct*100.0)
	}
	if (snap.UsedMarginUsd+mUsd)/postEqUsd > contracts.MaxTotalMarginPct+1e-12 {
		return "MAX_TOTAL_MARGIN_EXCEEDED", fmt.Sprintf("Total margin utilization %.2f%% exceeds %.1f%% ceiling.", ((snap.UsedMarginUsd+mUsd)/postEqUsd)*100.0, contracts.MaxTotalMarginPct*100.0)
	}
	if mUsd > acct.AvailUsdtUsd*AvailMarginUtilizationCap+1e-9 {
		return "INSUFFICIENT_AVAILABLE_MARGIN", fmt.Sprintf("Required margin $%.2f exceeds spendable USDT cap $%.2f.", mUsd, acct.AvailUsdtUsd*AvailMarginUtilizationCap)
	}
	return "", ""
}

// PreCheckOrder runs the mandatory Go pre-dispatch verification gate on any order (OPEN, CLOSE, FULL_CLOSE, MOVE_SL, REPAIR_SL).
func PreCheckOrder(req PreCheckRequest) PreCheckResult {
	snap := ComputePortfolioRisk(req.Account, req.Positions)

	if strings.TrimSpace(req.FloorsPath) != "" {
		if err := VerifyImmutableFloorsFile(req.FloorsPath); err != nil {
			return PreCheckResult{
				Allowed:     false,
				BlockCode:   "FLOORS_HASH_MISMATCH",
				BlockReason: err.Error(),
				Plan:        blockedPlan("FLOORS_HASH_MISMATCH", err.Error(), 0, req.Order.SlPx, req.Order.TpPx, 0, 0, 0, 0, 0, 0, 0),
				Portfolio:   snap,
			}
		}
	}

	act := strings.ToUpper(strings.TrimSpace(req.Order.Action))
	switch act {
	case "CLOSE", "FULL_CLOSE", "CLOSE_PERP", "REDUCE", "PARTIAL_CLOSE", "REDUCE_PERP", "MOVE_SL", "REPAIR_SL":
		var matchedPos *contracts.TrackedPosition
		targetInst := strings.TrimSpace(req.Order.InstId)
		if sp, ok := LookupInstrument(targetInst); ok {
			targetInst = sp.InstId
		}
		for i := range req.Positions {
			pInst := strings.TrimSpace(req.Positions[i].InstId)
			if sp, ok := LookupInstrument(pInst); ok {
				pInst = sp.InstId
			}
			if pInst == targetInst && req.Positions[i].Contracts > 0 {
				matchedPos = &req.Positions[i]
				break
			}
		}
		if err := ValidateRiskReducingAction(act, req.Account, matchedPos, req.Order.SlPx, req.Order.CloseFraction); err != nil {
			code := "RISK_REDUCING_BLOCKED"
			if idx := strings.IndexByte(err.Error(), ':'); idx > 0 {
				code = strings.TrimSpace(err.Error()[:idx])
			}
			return PreCheckResult{
				Allowed:     false,
				BlockCode:   code,
				BlockReason: err.Error(),
				Plan:        blockedPlan(code, err.Error(), req.Order.LimitPx, req.Order.SlPx, req.Order.TpPx, 0, 0, 0, 0, 0, 0, 0),
				Portfolio:   snap,
			}
		}
		contractsQty := 0.0
		if matchedPos != nil {
			contractsQty = matchedPos.Contracts
		}
		plan := contracts.SizingPlan{
			Allowed:   true,
			Contracts: contractsQty,
			Leverage:  1,
			LimitPx:   req.Order.LimitPx,
			SlPx:      req.Order.SlPx,
			TpPx:      req.Order.TpPx,
		}
		return PreCheckResult{
			Allowed:   true,
			Plan:      plan,
			Portfolio: snap,
		}

	case "OPEN", "":
		if req.KernelPlan != nil && !req.KernelPlan.Allowed {
			code := req.KernelPlan.BlockCode
			if code == "" {
				code = "KERNEL_PLAN_REJECTED"
			}
			return PreCheckResult{
				Allowed:     false,
				BlockCode:   code,
				BlockReason: req.KernelPlan.BlockReason,
				Plan:        *req.KernelPlan,
				Portfolio:   snap,
			}
		}

		desiredLimit := req.Order.LimitPx
		if desiredLimit <= 0 && req.KernelPlan != nil && req.KernelPlan.LimitPx > 0 {
			desiredLimit = req.KernelPlan.LimitPx
		}
		slPx := req.Order.SlPx
		if slPx <= 0 && req.KernelPlan != nil && req.KernelPlan.SlPx > 0 {
			slPx = req.KernelPlan.SlPx
		}
		tpPx := req.Order.TpPx
		if tpPx == nil && req.KernelPlan != nil && req.KernelPlan.TpPx != nil {
			tpPx = req.KernelPlan.TpPx
		}
		riskPct := req.Order.RiskPct
		if req.KernelPlan != nil {
			// Do NOT copy post-brake KernelPlan.RiskPct into SolveEntrySizing (which applies snap.DdRiskMult),
			// otherwise 12%..15% DD (0.5x) would double-halve valid KernelPlans (0.95% -> 0.475%)!
			tierMax := contracts.PerpRoutineCapPct
			if req.Order.IsAPlus {
				tierMax = contracts.PerpAPlusCapPct
			}
			if riskPct <= 0 || math.Abs(riskPct-req.KernelPlan.RiskPct) <= 1e-5 {
				riskPct = tierMax
			}
		}
		maxLev := req.Order.MaxLever
		if maxLev <= 0 && req.KernelPlan != nil && req.KernelPlan.Leverage > 0 {
			maxLev = req.KernelPlan.Leverage
		}

		goPlan := SolveEntrySizing(
			req.Order.InstId,
			req.Order.Side,
			req.Quote,
			desiredLimit,
			slPx,
			tpPx,
			req.Order.TargetMarginUsd,
			riskPct,
			req.Order.IsAPlus,
			maxLev,
			req.Account,
			req.Positions,
		)
		if !goPlan.Allowed {
			return PreCheckResult{
				Allowed:     false,
				BlockCode:   goPlan.BlockCode,
				BlockReason: goPlan.BlockReason,
				Plan:        goPlan,
				Portfolio:   snap,
			}
		}

		if req.KernelPlan != nil {
			spec, _ := LookupInstrument(req.Order.InstId)
			sideSign, _, _ := parseSideSign(req.Order.Side)
			if code, reason := auditProposedKernelPlan(spec, sideSign, req.Quote, req.Account, snap, req.Order.IsAPlus, req.Order.RiskPct, req.Order.MaxLever, *req.KernelPlan); code != "" {
				return PreCheckResult{
					Allowed:     false,
					BlockCode:   code,
					BlockReason: reason,
					Plan:        blockedPlan(code, reason, req.KernelPlan.LimitPx, req.KernelPlan.SlPx, req.KernelPlan.TpPx, goPlan.SpreadBps, goPlan.SlippageBps, 0, 0, 0, goPlan.StopDistPct, 0),
					Portfolio:   snap,
				}
			}
			// Never scale contracts or leverage above either Go solver or KernelPlan!
			if req.KernelPlan.Contracts < goPlan.Contracts {
				finalContracts := FloorToStep(req.KernelPlan.Contracts, spec.LotSz)
				if finalContracts+1e-12 < spec.MinSz {
					return PreCheckResult{
						Allowed:     false,
						BlockCode:   "BELOW_MIN_SIZE",
						BlockReason: "Combined Kernel+Go contract floor fell below minSz.",
						Plan:        blockedPlan("BELOW_MIN_SIZE", "Combined Kernel+Go contract floor fell below minSz.", goPlan.LimitPx, goPlan.SlPx, goPlan.TpPx, goPlan.SpreadBps, goPlan.SlippageBps, goPlan.Leverage, goPlan.LiqPx, goPlan.LiqSafetyRatio, goPlan.StopDistPct, goPlan.MarginLossPct),
						Portfolio:   snap,
					}
				}
				lev := goPlan.Leverage
				if req.KernelPlan.Leverage > 0 && req.KernelPlan.Leverage < lev {
					lev = req.KernelPlan.Leverage
				}
				slDistPx := sideSign * (goPlan.LimitPx - goPlan.SlPx)
				liqPx, liqRatio := EvaluateLiqSafety(goPlan.LimitPx, slDistPx, sideSign, lev)
				sdPct, mlPct, _ := marginLossWithinCap(goPlan.LimitPx, goPlan.SlPx, slDistPx, spec.TickSz, lev)
				unitNotional := goPlan.LimitPx * spec.CtVal
				unitRisk := slDistPx*spec.CtVal + SwapTakerFeePerSide*(goPlan.LimitPx+goPlan.SlPx)*spec.CtVal + StopSlippageBufferRate*goPlan.SlPx*spec.CtVal

				goPlan.Contracts = finalContracts
				goPlan.Leverage = lev
				goPlan.NotionalUsd = finalContracts * unitNotional
				goPlan.MarginUsd = goPlan.NotionalUsd / float64(lev)
				goPlan.RiskUsd = finalContracts * unitRisk
				goPlan.RiskPct = goPlan.RiskUsd / req.Account.TotalEqUsd
				goPlan.LiqPx = liqPx
				goPlan.LiqSafetyRatio = liqRatio
				goPlan.StopDistPct = sdPct
				goPlan.MarginLossPct = mlPct
				goPlan.WideStopWarning = goPlan.MarginUsd < MinTargetMarginWarnUsd
			}
		}

		return PreCheckResult{
			Allowed:   true,
			Plan:      goPlan,
			Portfolio: snap,
		}

	default:
		reason := fmt.Sprintf("Unsupported order action %q", req.Order.Action)
		return PreCheckResult{
			Allowed:     false,
			BlockCode:   "INVALID_ORDER_ACTION",
			BlockReason: reason,
			Plan:        blockedPlan("INVALID_ORDER_ACTION", reason, 0, 0, nil, 0, 0, 0, 0, 0, 0, 0),
			Portfolio:   snap,
		}
	}
}

// ValidateEntryPlan is a one-call convenience gate for callers holding a Rust Kernel SizingPlan before okxexec dispatch.
func ValidateEntryPlan(
	acct contracts.AccountState,
	positions []contracts.TrackedPosition,
	quote contracts.LiveQuote,
	instId string,
	side string,
	isAPlus bool,
	plan contracts.SizingPlan,
) error {
	res := PreCheckOrder(PreCheckRequest{
		Account:   acct,
		Positions: positions,
		Quote:     quote,
		Order: contracts.OrderCheckPayload{
			Action:  "OPEN",
			InstId:  instId,
			Side:    side,
			LimitPx: plan.LimitPx,
			SlPx:    plan.SlPx,
			TpPx:    plan.TpPx,
			RiskPct: 0, // Leave 0 so active tier ceiling (e.g. 1.0% at 12% DD) validates plan without double-halving!
			IsAPlus: isAPlus,
		},
		KernelPlan: &plan,
	})
	return res.Err()
}
