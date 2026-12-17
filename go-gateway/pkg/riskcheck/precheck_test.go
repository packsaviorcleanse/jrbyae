// 📡 free trading signals — daily picks: https://194-242-56-10.sslip.io/m/gh
package riskcheck

import (
	"os"
	"path/filepath"
	"testing"

	"aether-v9/pkg/contracts"
)

func sampleAccount() contracts.AccountState {
	return contracts.AccountState{
		TotalEqUsd:   1000.0,
		AvailUsdtUsd: 1000.0,
		UnitNav:      1.0,
		PeakUnitNav:  1.0,
		TwrDdPct:     1.0,
	}
}

func sampleQuote(instId string, mid, spreadBps float64) contracts.LiveQuote {
	half := mid * (spreadBps / 20_000.0)
	return contracts.LiveQuote{
		InstId:       instId,
		Bid1:         mid - half,
		Ask1:         mid + half,
		BidSz1:       100,
		AskSz1:       100,
		Depth5BidUsd: 200_000,
		Depth5AskUsd: 200_000,
		MarkPx:       mid,
		LastPx:       mid,
		Open24h:      mid,
		TsMs:         1_700_000_000_000,
	}
}

func samplePos(instId, side string, contractsQty, entryPx, slPx, covered float64, lev int) contracts.TrackedPosition {
	ctVal := 1.0
	if sp, ok := LookupInstrument(instId); ok {
		ctVal = sp.CtVal
	}
	if lev < 1 {
		lev = 1
	}
	return contracts.TrackedPosition{
		InstId:             instId,
		Side:               side,
		Contracts:          contractsQty,
		EntryPx:            entryPx,
		MarkPx:             entryPx,
		MarginUsd:          (entryPx * contractsQty * ctVal) / float64(lev),
		Leverage:           lev,
		CurrentSlPx:        slPx,
		InitialRiskDistPx:  absF(entryPx - slPx),
		BestPx:             entryPx,
		WorstPx:            entryPx,
		SlCoveredContracts: covered,
		SlAlgoId:           "algo_1",
		Profile:            "RUNNER_PURE",
	}
}

func absF(x float64) float64 {
	if x < 0 {
		return -x
	}
	return x
}

func TestSection2_2Fixed4StepSizingAndMarginLoss20Pct(t *testing.T) {
	acct := sampleAccount() // $1,000 equity
	q := sampleQuote("SPY-USDT-SWAP", 500.0, 2.0)

	// 1. 3.0% stop ($500 -> $485): 0.03 * 5 = 15% <= 20% => selects 5x!
	// Even when TargetMarginUsd = 95.0, Step 2/4 must size strictly from risk ($25 / ~3.13% = ~$800 notional => ~$160 margin > $95).
	res3 := PreCheckOrder(PreCheckRequest{
		Account: acct,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:          "OPEN",
			InstId:          "SPY-USDT-SWAP",
			Side:            "long",
			LimitPx:         500.0,
			SlPx:            485.0,
			TargetMarginUsd: 95.0,
			RiskPct:         0.025,
			MaxLever:        5,
		},
	})
	if !res3.Allowed {
		t.Fatalf("expected 3%% stop allowed, got %s: %s", res3.BlockCode, res3.BlockReason)
	}
	if res3.Plan.Leverage != 5 {
		t.Fatalf("expected 5x leverage on 3%% stop, got %dx", res3.Plan.Leverage)
	}
	if res3.Plan.MarginLossPct > contracts.MaxSingleMarginLossPct {
		t.Fatalf("marginLossPct %.4f > 0.20", res3.Plan.MarginLossPct)
	}
	if res3.Plan.RiskPct > 0.025 {
		t.Fatalf("riskPct %.6f exceeded 0.025 cap", res3.Plan.RiskPct)
	}
	if res3.Plan.MarginUsd <= 120.0 {
		t.Fatalf("expected risk-sized margin > $120 without $95 cap, got $%.2f", res3.Plan.MarginUsd)
	}
	if res3.Plan.WideStopWarning {
		t.Fatalf("unexpected wideStopWarning when margin is $%.2f >= $55", res3.Plan.MarginUsd)
	}

	// 2. 3.8% stop ($500 -> $481) => 5x; 4.2% stop ($500 -> $479) => 4x!
	res38 := PreCheckOrder(PreCheckRequest{
		Account: acct,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:   "OPEN",
			InstId:   "SPY-USDT-SWAP",
			Side:     "long",
			LimitPx:  500.0,
			SlPx:     481.0,
			RiskPct:  0.020,
			MaxLever: 5,
		},
	})
	if !res38.Allowed || res38.Plan.Leverage != 5 || res38.Plan.RiskUsd/res38.Plan.MarginUsd > 0.20 {
		t.Fatalf("expected 5x on 3.8%% stop with eff margin loss <=20%%, got allowed=%v lev=%d", res38.Allowed, res38.Plan.Leverage)
	}

	res42 := PreCheckOrder(PreCheckRequest{
		Account: acct,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:   "OPEN",
			InstId:   "SPY-USDT-SWAP",
			Side:     "long",
			LimitPx:  500.0,
			SlPx:     479.0,
			RiskPct:  0.020,
			MaxLever: 5,
		},
	})
	if !res42.Allowed || res42.Plan.Leverage != 4 || res42.Plan.RiskUsd/res42.Plan.MarginUsd > 0.20 {
		t.Fatalf("expected 4x on 4.2%% stop, got allowed=%v lev=%d", res42.Allowed, res42.Plan.Leverage)
	}

	// 3. 8.0% stop ($500 -> $460): 0.20 / 0.08 = 2.5 => selects 2x!
	// On $350 equity @ 2.0% risk, margin < $55 => WideStopWarning = true, never inflated to $55!
	smallAcct := sampleAccount()
	smallAcct.TotalEqUsd = 350.0
	smallAcct.AvailUsdtUsd = 350.0
	res8 := PreCheckOrder(PreCheckRequest{
		Account: smallAcct,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:          "OPEN",
			InstId:          "SPY-USDT-SWAP",
			Side:            "long",
			LimitPx:         500.0,
			SlPx:            460.0,
			TargetMarginUsd: 95.0,
			RiskPct:         0.020,
			MaxLever:        5,
		},
	})
	if !res8.Allowed {
		t.Fatalf("expected 8%% stop allowed, got %s: %s", res8.BlockCode, res8.BlockReason)
	}
	if res8.Plan.Leverage != 2 {
		t.Fatalf("expected 2x leverage on 8%% stop, got %dx", res8.Plan.Leverage)
	}
	if res8.Plan.MarginUsd >= 55.0 || !res8.Plan.WideStopWarning {
		t.Fatalf("expected margin < $55 with wideStopWarning=true, got margin=$%.2f warn=%v", res8.Plan.MarginUsd, res8.Plan.WideStopWarning)
	}
	if res8.Plan.RiskPct > 0.020 {
		t.Fatalf("risk inflated above 2.0%% cap: %.5f", res8.Plan.RiskPct)
	}

	// 4. > 20.0% stop ($500 -> $395 = 21%) => REJECT even at 1x with MARGIN_LOSS_CAP_EXCEEDED!
	res21 := PreCheckOrder(PreCheckRequest{
		Account: acct,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:   "OPEN",
			InstId:   "SPY-USDT-SWAP",
			Side:     "long",
			LimitPx:  500.0,
			SlPx:     395.0,
			RiskPct:  0.030,
			MaxLever: 5,
		},
	})
	if res21.Allowed || res21.BlockCode != "MARGIN_LOSS_CAP_EXCEEDED" {
		t.Fatalf("expected MARGIN_LOSS_CAP_EXCEEDED on 21%% stop, got allowed=%v code=%s", res21.Allowed, res21.BlockCode)
	}
}

func TestSection2_1PortfolioCeilingsAndTamperedKernelPlanRejection(t *testing.T) {
	acct := sampleAccount() // $1,000 equity

	// 1. BE-lock zero-risk requires 100% SL coverage at/past breakeven + RT fees + slippage
	pos1Tick := samplePos("BTC-USDT-SWAP", "long", 1.0, 100_000.0, 100_000.1, 1.0, 5)
	snap1Tick := ComputePortfolioRisk(acct, []contracts.TrackedPosition{pos1Tick})
	if snap1Tick.OpenRiskUsd <= 0 {
		t.Fatalf("1 tick above entry must NOT zero open risk before fees+slippage are covered")
	}

	posBe := samplePos("BTC-USDT-SWAP", "long", 1.0, 100_000.0, 100_200.0, 1.0, 5)
	snapBe := ComputePortfolioRisk(acct, []contracts.TrackedPosition{posBe})
	if snapBe.OpenRiskUsd != 0 || snapBe.CryptoBetaLongPct != 0 {
		t.Fatalf("expected 0 open risk on 100%% covered BE+ position, got %.4f", snapBe.OpenRiskUsd)
	}

	posPartialCov := samplePos("BTC-USDT-SWAP", "long", 1.0, 100_000.0, 100_200.0, 0.99, 5)
	if ComputePortfolioRisk(acct, []contracts.TrackedPosition{posPartialCov}).OpenRiskUsd <= 0 {
		t.Fatalf("missing 0.01 lot SL coverage must NOT zero open risk")
	}

	// 2. Slots: Crypto <= 2, US <= 4, Metals <= 2, Total <= 6
	posEth := samplePos("ETH-USDT-SWAP", "long", 1.0, 3_000.0, 3_010.0, 1.0, 5)
	res3rdCrypto := PreCheckOrder(PreCheckRequest{
		Account:   acct,
		Positions: []contracts.TrackedPosition{posBe, posEth},
		Quote:     sampleQuote("SOL-USDT-SWAP", 200.0, 2.0),
		Order: contracts.OrderCheckPayload{
			Action:  "OPEN",
			InstId:  "SOL-USDT-SWAP",
			Side:    "long",
			LimitPx: 200.0,
			SlPx:    194.0,
			RiskPct: 0.020,
		},
	})
	if res3rdCrypto.Allowed || res3rdCrypto.BlockCode != "MAX_CRYPTO_SLOTS_REACHED" {
		t.Fatalf("expected MAX_CRYPTO_SLOTS_REACHED, got %v / %s", res3rdCrypto.Allowed, res3rdCrypto.BlockCode)
	}

	// 3. Crypto-Beta Same-Side <= 9.0% (opposite direction allowed)
	posBtc45 := samplePos("BTC-USDT-SWAP", "long", 1.5, 100_000.0, 97_000.0, 1.5, 5)
	posEth45 := samplePos("ETH-USDT-SWAP", "long", 5.0, 3_000.0, 2_910.0, 5.0, 5)
	qMstr := sampleQuote("MSTR-USDT-SWAP", 400.0, 2.0)

	resBetaLong := PreCheckOrder(PreCheckRequest{
		Account:   acct,
		Positions: []contracts.TrackedPosition{posBtc45, posEth45},
		Quote:     qMstr,
		Order: contracts.OrderCheckPayload{
			Action:  "OPEN",
			InstId:  "MSTR-USDT-SWAP",
			Side:    "long",
			LimitPx: 400.0,
			SlPx:    388.0,
			RiskPct: 0.020,
		},
	})
	if resBetaLong.Allowed || resBetaLong.BlockCode != "CRYPTO_BETA_CAP_EXCEEDED" {
		t.Fatalf("expected CRYPTO_BETA_CAP_EXCEEDED, got %v / %s", resBetaLong.Allowed, resBetaLong.BlockCode)
	}

	resBetaShort := PreCheckOrder(PreCheckRequest{
		Account:   acct,
		Positions: []contracts.TrackedPosition{posBtc45, posEth45},
		Quote:     qMstr,
		Order: contracts.OrderCheckPayload{
			Action:  "OPEN",
			InstId:  "MSTR-USDT-SWAP",
			Side:    "short",
			LimitPx: 400.0,
			SlPx:    412.0,
			RiskPct: 0.020,
		},
	})
	if !resBetaShort.Allowed {
		t.Fatalf("expected opposite-side MSTR short allowed, got %s: %s", resBetaShort.BlockCode, resBetaShort.BlockReason)
	}

	// 4. Total Margin Utilization <= 70.0%
	acctMgn := sampleAccount()
	acctMgn.UsedMarginUsd = 685.0
	resMgnCapped := PreCheckOrder(PreCheckRequest{
		Account: acctMgn,
		Quote:   sampleQuote("NVDA-USDT-SWAP", 140.0, 2.0),
		Order: contracts.OrderCheckPayload{
			Action:   "OPEN",
			InstId:   "NVDA-USDT-SWAP",
			Side:     "long",
			LimitPx:  140.0,
			SlPx:     137.2,
			RiskPct:  0.030,
			MaxLever: 5,
		},
	})
	if !resMgnCapped.Allowed {
		t.Fatalf("expected margin-capped NVDA allowed, got %s", resMgnCapped.BlockCode)
	}
	if (acctMgn.UsedMarginUsd+resMgnCapped.Plan.MarginUsd)/acctMgn.TotalEqUsd > contracts.MaxTotalMarginPct {
		t.Fatalf("total margin exceeded 70%%: %.4f", (acctMgn.UsedMarginUsd+resMgnCapped.Plan.MarginUsd)/acctMgn.TotalEqUsd)
	}

	acctMgn.UsedMarginUsd = 701.0
	resMgnBlocked := PreCheckOrder(PreCheckRequest{
		Account: acctMgn,
		Quote:   sampleQuote("NVDA-USDT-SWAP", 140.0, 2.0),
		Order: contracts.OrderCheckPayload{
			Action:  "OPEN",
			InstId:  "NVDA-USDT-SWAP",
			Side:    "long",
			LimitPx: 140.0,
			SlPx:    137.2,
			RiskPct: 0.020,
		},
	})
	if resMgnBlocked.Allowed || resMgnBlocked.BlockCode != "MAX_TOTAL_MARGIN_EXCEEDED" {
		t.Fatalf("expected MAX_TOTAL_MARGIN_EXCEEDED, got %v / %s", resMgnBlocked.Allowed, resMgnBlocked.BlockCode)
	}

	// 5. Microstructure spread > 15 bps & slippage > 15 bps blocked
	resSpread := PreCheckOrder(PreCheckRequest{
		Account: acct,
		Quote:   sampleQuote("BTC-USDT-SWAP", 100_000.0, 16.0),
		Order: contracts.OrderCheckPayload{
			Action:  "OPEN",
			InstId:  "BTC-USDT-SWAP",
			Side:    "long",
			SlPx:    97_000.0,
			RiskPct: 0.020,
		},
	})
	if resSpread.Allowed || resSpread.BlockCode != "MAX_SPREAD_EXCEEDED" {
		t.Fatalf("expected MAX_SPREAD_EXCEEDED, got %v / %s", resSpread.Allowed, resSpread.BlockCode)
	}

	// 6. Tampered / inflated KernelPlan passed to PreCheckOrder MUST be caught and rejected by Go audit!
	badKernelPlan := contracts.SizingPlan{
		Allowed:        true,
		Contracts:      2.0,
		Leverage:       5, // Illegal 5x on 8% stop (8% * 5 = 40% > 20% margin loss!)
		LimitPx:        500.0,
		SlPx:           460.0,
		LiqSafetyRatio: 2.5,
	}
	if err := ValidateEntryPlan(acct, nil, sampleQuote("SPY-USDT-SWAP", 500.0, 2.0), "SPY-USDT-SWAP", "long", false, badKernelPlan); err == nil {
		t.Fatalf("expected Go audit to reject tampered KernelPlan with 5x on 8%% stop")
	}
}

func TestSection2_3All5CircuitBreakersPartialCloseBanAndFloorsDigest(t *testing.T) {
	q := sampleQuote("SPY-USDT-SWAP", 500.0, 2.0)

	// 1. 8% DD => risk <= 2.0% (even for A+), leverage <= 3x
	acct8 := sampleAccount()
	acct8.TwrDdPct = 8.5
	res8 := PreCheckOrder(PreCheckRequest{
		Account: acct8,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:   "OPEN",
			InstId:   "SPY-USDT-SWAP",
			Side:     "long",
			LimitPx:  500.0,
			SlPx:     485.0,
			RiskPct:  0.045,
			MaxLever: 5,
			IsAPlus:  true,
		},
	})
	if !res8.Allowed || res8.Plan.RiskPct > 0.020 || res8.Plan.Leverage != 3 {
		t.Fatalf("8%% DD expected allowed with risk<=2%% and lev=3x, got allowed=%v risk=%.4f lev=%d", res8.Allowed, res8.Plan.RiskPct, res8.Plan.Leverage)
	}

	// 2. 12% DD => non-A+ blocked (DD_12PCT_APLUS_ONLY), A+ allowed with halved risk (<= 1.0%) & lev <= 3x
	acct12 := sampleAccount()
	acct12.TwrDdPct = 12.4
	res12Routine := PreCheckOrder(PreCheckRequest{
		Account: acct12,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:  "OPEN",
			InstId:  "SPY-USDT-SWAP",
			Side:    "long",
			LimitPx: 500.0,
			SlPx:    485.0,
			RiskPct: 0.025,
			IsAPlus: false,
		},
	})
	if res12Routine.Allowed || res12Routine.BlockCode != "DD_12PCT_APLUS_ONLY" {
		t.Fatalf("expected DD_12PCT_APLUS_ONLY, got %v / %s", res12Routine.Allowed, res12Routine.BlockCode)
	}

	res12APlus := PreCheckOrder(PreCheckRequest{
		Account: acct12,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:   "OPEN",
			InstId:   "SPY-USDT-SWAP",
			Side:     "long",
			LimitPx:  500.0,
			SlPx:     485.0,
			RiskPct:  0.040,
			MaxLever: 5,
			IsAPlus:  true,
		},
	})
	if !res12APlus.Allowed || res12APlus.Plan.RiskPct > 0.010 || res12APlus.Plan.Leverage > 3 {
		t.Fatalf("12%% DD A+ expected risk<=1.0%% and lev<=3x, got allowed=%v risk=%.4f lev=%d", res12APlus.Allowed, res12APlus.Plan.RiskPct, res12APlus.Plan.Leverage)
	}

	// 3. 15% DD => Close-only (DD_15PCT_CLOSE_ONLY)
	acct15 := sampleAccount()
	acct15.TwrDdPct = 15.1
	res15 := PreCheckOrder(PreCheckRequest{
		Account: acct15,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:  "OPEN",
			InstId:  "SPY-USDT-SWAP",
			Side:    "long",
			LimitPx: 500.0,
			SlPx:    485.0,
			RiskPct: 0.035,
			IsAPlus: true,
		},
	})
	if res15.Allowed || res15.BlockCode != "DD_15PCT_CLOSE_ONLY" {
		t.Fatalf("expected DD_15PCT_CLOSE_ONLY, got %v / %s", res15.Allowed, res15.BlockCode)
	}

	// 4. 20% DD OR Dd20FlattenPaused => DD_20PCT_FLATTEN_AND_PAUSE
	acct20 := sampleAccount()
	acct20.TwrDdPct = 20.0
	res20 := PreCheckOrder(PreCheckRequest{
		Account: acct20,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:  "OPEN",
			InstId:  "SPY-USDT-SWAP",
			Side:    "long",
			LimitPx: 500.0,
			SlPx:    485.0,
			RiskPct: 0.035,
			IsAPlus: true,
		},
	})
	if res20.Allowed || res20.BlockCode != "DD_20PCT_FLATTEN_AND_PAUSE" {
		t.Fatalf("expected DD_20PCT_FLATTEN_AND_PAUSE, got %v / %s", res20.Allowed, res20.BlockCode)
	}

	acctLatched := sampleAccount()
	acctLatched.TwrDdPct = 4.0
	acctLatched.Dd20FlattenPaused = true
	resLatched := PreCheckOrder(PreCheckRequest{
		Account: acctLatched,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:  "OPEN",
			InstId:  "SPY-USDT-SWAP",
			Side:    "long",
			LimitPx: 500.0,
			SlPx:    485.0,
			RiskPct: 0.025,
			IsAPlus: true,
		},
	})
	if resLatched.Allowed || resLatched.BlockCode != "DD_20PCT_FLATTEN_AND_PAUSE" {
		t.Fatalf("expected latched DD_20PCT_FLATTEN_AND_PAUSE, got %v / %s", resLatched.Allowed, resLatched.BlockCode)
	}

	// 5. 36h 2 consecutive stop-losses => STOPLOSS_STREAK_36H_PAUSED
	acctSl2 := sampleAccount()
	acctSl2.ConsecutiveSl36h = 2
	resSl2 := PreCheckOrder(PreCheckRequest{
		Account: acctSl2,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:  "OPEN",
			InstId:  "SPY-USDT-SWAP",
			Side:    "long",
			LimitPx: 500.0,
			SlPx:    485.0,
			RiskPct: 0.025,
			IsAPlus: true,
		},
	})
	if resSl2.Allowed || resSl2.BlockCode != "STOPLOSS_STREAK_36H_PAUSED" {
		t.Fatalf("expected STOPLOSS_STREAK_36H_PAUSED, got %v / %s", resSl2.Allowed, resSl2.BlockCode)
	}

	// 6. Fail-open CLOSE & MOVE_SL during 20% DD + Partial-Close Ban (Section 3.2)
	pos := samplePos("SPY-USDT-SWAP", "long", 1.0, 500.0, 485.0, 1.0, 5)
	resClose := PreCheckOrder(PreCheckRequest{
		Account:   acct20,
		Positions: []contracts.TrackedPosition{pos},
		Order: contracts.OrderCheckPayload{
			Action:        "CLOSE",
			InstId:        "SPY-USDT-SWAP",
			CloseFraction: 1.0,
		},
	})
	if !resClose.Allowed {
		t.Fatalf("expected 100%% CLOSE fail-open at 20%% DD, got %s: %s", resClose.BlockCode, resClose.BlockReason)
	}

	resMoveSl := PreCheckOrder(PreCheckRequest{
		Account:   acct20,
		Positions: []contracts.TrackedPosition{pos},
		Order: contracts.OrderCheckPayload{
			Action: "MOVE_SL",
			InstId: "SPY-USDT-SWAP",
			SlPx:   495.0,
		},
	})
	if !resMoveSl.Allowed {
		t.Fatalf("expected monotonic MOVE_SL fail-open at 20%% DD, got %s", resMoveSl.BlockCode)
	}

	resPartial := PreCheckOrder(PreCheckRequest{
		Account:   acct8,
		Positions: []contracts.TrackedPosition{pos},
		Order: contracts.OrderCheckPayload{
			Action:        "PARTIAL_CLOSE",
			InstId:        "SPY-USDT-SWAP",
			CloseFraction: 0.4,
		},
	})
	if resPartial.Allowed || resPartial.BlockCode != "PARTIAL_CLOSE_PROHIBITED" {
		t.Fatalf("expected PARTIAL_CLOSE_PROHIBITED, got %v / %s", resPartial.Allowed, resPartial.BlockCode)
	}

	resCloseHalf := PreCheckOrder(PreCheckRequest{
		Account:   acct8,
		Positions: []contracts.TrackedPosition{pos},
		Order: contracts.OrderCheckPayload{
			Action:        "CLOSE",
			InstId:        "SPY-USDT-SWAP",
			CloseFraction: 0.5,
		},
	})
	if resCloseHalf.Allowed || resCloseHalf.BlockCode != "PARTIAL_CLOSE_PROHIBITED" {
		t.Fatalf("expected PARTIAL_CLOSE_PROHIBITED on CLOSE with 0.5 fraction, got %v / %s", resCloseHalf.Allowed, resCloseHalf.BlockCode)
	}

	// 7. Immutable floors SHA-256 verification (real file passes, tampered file rejected)
	realFloors := filepath.Join("..", "..", "..", "scripts", "immutable_floors.mjs")
	if _, err := os.Stat(realFloors); err == nil {
		if err := VerifyImmutableFloorsFile(realFloors); err != nil {
			t.Fatalf("expected real immutable_floors.mjs to pass SHA-256 check, got %v", err)
		}
	}
	tmpTampered := filepath.Join(t.TempDir(), "immutable_floors.mjs")
	_ = os.WriteFile(tmpTampered, []byte("// tampered"), 0o644)
	resTampered := PreCheckOrder(PreCheckRequest{
		Account:    sampleAccount(),
		Quote:      q,
		FloorsPath: tmpTampered,
		Order: contracts.OrderCheckPayload{
			Action:  "OPEN",
			InstId:  "SPY-USDT-SWAP",
			Side:    "long",
			LimitPx: 500.0,
			SlPx:    485.0,
			RiskPct: 0.020,
		},
	})
	if resTampered.Allowed || resTampered.BlockCode != "FLOORS_HASH_MISMATCH" {
		t.Fatalf("expected FLOORS_HASH_MISMATCH on tampered floors, got %v / %s", resTampered.Allowed, resTampered.BlockCode)
	}
}

func TestRedTeam134NoDoubleHalvingMoveSlRepairSlAndInferredMargin(t *testing.T) {
	q := sampleQuote("SPY-USDT-SWAP", 500.0, 2.0)

	// 1. ValidateEntryPlan & PreCheckOrder at TwrDdPct = 12.5% with valid post-brake KernelPlan (RiskPct = 0.0095, IsAPlus = true)
	// MUST NOT double-halve 0.0095 -> 0.00475 and MUST preserve full valid contracts!
	acct12 := sampleAccount()
	acct12.TwrDdPct = 12.5
	// 0.60 cts of SPY @ 500 ($300 notional), SL 485 (3% = $15 + ~$0.45 fee/slip => $9.27 = 0.927% <= 1.0% @ 3x)
	validAPlusPlan := contracts.SizingPlan{
		Allowed:        true,
		Contracts:      0.60,
		Leverage:       3,
		LimitPx:        500.0,
		SlPx:           485.0,
		NotionalUsd:    300.0,
		MarginUsd:      100.0,
		RiskUsd:        9.44,
		RiskPct:        0.00944,
		StopDistPct:    0.03,
		MarginLossPct:  0.0944,
		LiqSafetyRatio: 10.8,
	}
	if err := ValidateEntryPlan(acct12, nil, q, "SPY-USDT-SWAP", "long", true, validAPlusPlan); err != nil {
		t.Fatalf("ValidateEntryPlan at 12.5%% DD falsely rejected valid 0.944%% A+ KernelPlan: %v", err)
	}
	// Also test PreCheckOrder when caller copies cand.Sizing.RiskPct onto Order.RiskPct alongside KernelPlan
	resCopied := PreCheckOrder(PreCheckRequest{
		Account: acct12,
		Quote:   q,
		Order: contracts.OrderCheckPayload{
			Action:   "OPEN",
			InstId:   "SPY-USDT-SWAP",
			Side:     "long",
			LimitPx:  500.0,
			SlPx:     485.0,
			RiskPct:  validAPlusPlan.RiskPct,
			MaxLever: 3,
			IsAPlus:  true,
		},
		KernelPlan: &validAPlusPlan,
	})
	if !resCopied.Allowed || resCopied.Plan.Contracts != 0.60 {
		t.Fatalf("PreCheckOrder double-halved copied KernelPlan at 12.5%% DD: allowed=%v cts=%v err=%s", resCopied.Allowed, resCopied.Plan.Contracts, resCopied.BlockReason)
	}
	// Meanwhile, an over-cap KernelPlan (1.4% > 1.0%) at 12.5% DD MUST still be rejected!
	overCapPlan := validAPlusPlan
	overCapPlan.Contracts = 0.90
	overCapPlan.RiskPct = 0.0141
	if err := ValidateEntryPlan(acct12, nil, q, "SPY-USDT-SWAP", "long", true, overCapPlan); err == nil {
		t.Fatalf("ValidateEntryPlan at 12.5%% DD failed to reject 1.41%% (>1.0%%) KernelPlan")
	}

	// 2. Wide-stop position (8% stop: 500 -> 460) with Leverage=0 and MarginUsd=0 MUST infer 2x ($250 margin, NOT $100 @ 5x)
	wideNoLev := samplePos("SPY-USDT-SWAP", "long", 1.0, 500.0, 460.0, 1.0, 2)
	wideNoLev.Leverage = 0
	wideNoLev.MarginUsd = 0
	snapInf := ComputePortfolioRisk(sampleAccount(), []contracts.TrackedPosition{wideNoLev})
	if absF(snapInf.UsedMarginUsd-250.0) > 1e-6 {
		t.Fatalf("expected inferred 2x used margin $250.00 on 8%% stop with Leverage=0, got $%.2f", snapInf.UsedMarginUsd)
	}

	// 3. MOVE_SL & REPAIR_SL wrong-side-of-mark, currentSlPx==0 bypass guard, and gapped-mark REPAIR_SL fail-open
	acct := sampleAccount()
	posLive := samplePos("SPY-USDT-SWAP", "long", 1.0, 500.0, 485.0, 1.0, 5)
	if err := ValidateRiskReducingAction("MOVE_SL", acct, &posLive, 500.0, 0); err == nil {
		t.Fatalf("expected MOVE_SL at markPx to fail")
	}
	if err := ValidateRiskReducingAction("REPAIR_SL", acct, &posLive, 501.0, 0); err == nil {
		t.Fatalf("expected REPAIR_SL above markPx on long to fail")
	}

	posNoSl := samplePos("SPY-USDT-SWAP", "long", 1.0, 500.0, 0, 0, 5)
	posNoSl.InitialRiskDistPx = 0
	if err := ValidateRiskReducingAction("MOVE_SL", acct, &posNoSl, 250.0, 0); err == nil {
		t.Fatalf("expected MOVE_SL with currentSlPx=0 and -50%% stop to fail 20%% margin loss / liq safety")
	}
	if err := ValidateRiskReducingAction("MOVE_SL", acct, &posNoSl, 490.0, 0); err != nil {
		t.Fatalf("expected compliant MOVE_SL with currentSlPx=0 to succeed, got %v", err)
	}

	posGapped := samplePos("SPY-USDT-SWAP", "long", 1.0, 500.0, 0, 0, 5)
	posGapped.MarkPx = 475.0
	if err := ValidateRiskReducingAction("REPAIR_SL", acct, &posGapped, 470.0, 0); err != nil {
		t.Fatalf("expected REPAIR_SL fail-open on gapped solvent mark, got %v", err)
	}
	if err := ValidateRiskReducingAction("REPAIR_SL", acct, &posGapped, 380.0, 0); err == nil {
		t.Fatalf("expected REPAIR_SL below isolated liquidation price to fail")
	}
}
