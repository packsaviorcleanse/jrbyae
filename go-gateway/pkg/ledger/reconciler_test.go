package ledger

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"aether-v9/pkg/contracts"
	"aether-v9/pkg/okxexec"
)

func TestReconcilerFullV10AuditTrailAndSplitSlSync(t *testing.T) {
	tmp := t.TempDir()
	cfg := &contracts.V9Config{Version: "10.0.0"}
	cfg.Trading.DefaultLeverage = 5
	cfg.Trading.DefaultExitProfile = "RUNNER_PURE"

	// Seed active genome version on disk.
	_ = os.MkdirAll(filepath.Join(tmp, "state", "v9"), 0o755)
	_ = os.WriteFile(
		filepath.Join(tmp, "state", "v9", "active_genome.json"),
		[]byte(`{"genomeId":"v10_wfo_gen7","generation":7}`),
		0o644,
	)

	mgr := NewManager(tmp, cfg)

	// Initial account reconcile to establish baseline equity = $1000.
	_, _, _, err := mgr.Reconcile(&okxexec.RawAccountBundle{
		TotalEqUsd:   1000.0,
		AvailUsdtUsd: 1000.0,
	}, nil)
	if err != nil {
		t.Fatalf("initial Reconcile failed: %v", err)
	}

	// Open ETH position split across 3 child SL algo orders.
	openTs := time.Now().UTC().UnixMilli() - 3600_000
	err = mgr.RegisterOpenedPosition(contracts.TrackedPosition{
		InstId:             "ETH-USDT-SWAP",
		Side:               "long",
		Contracts:          3.0, // 3.0 * 0.1 ctVal * $3000 = $900 notional
		EntryPx:            3000.0,
		MarkPx:             3000.0,
		MarginUsd:          300.0, // 3x leverage
		Leverage:           3,
		CurrentSlPx:        2820.0, // $180 stop dist = 6.0% -> 3x lev (6%*3 = 18% <= 20% margin loss!)
		InitialRiskDistPx:  180.0,
		StopDistPct:        0.06,
		EntryRiskPct:       0.054,
		SlCoveredContracts: 3.0,
		SlAlgoIds:          []string{"algo_eth_1", "algo_eth_2", "algo_eth_3"},
		OpenedAtMs:         openTs,
		Profile:            "RUNNER_PURE",
		EntryReason:        "CONTINUATION: 4H+1H RS#1 breakout continuation",
	}, "v10ethopen1", "ord_eth_101")
	if err != nil {
		t.Fatalf("RegisterOpenedPosition failed: %v", err)
	}

	// Synchronously move all 3 child SL orders to BE+ 3030.0.
	if err := mgr.UpdatePositionSlMulti("ETH-USDT-SWAP", 3030.0, []string{"algo_eth_1b", "algo_eth_2b", "algo_eth_3b"}, "BE_PLUS_LOCK"); err != nil {
		t.Fatalf("UpdatePositionSlMulti failed: %v", err)
	}

	// Verify positions.json retains immutable InitialRiskDistPx=180 and all 3 new SlAlgoIds.
	loadedPos, err := mgr.LoadPositions()
	if err != nil || len(loadedPos) != 1 {
		t.Fatalf("LoadPositions expected 1 position, got %d (%v)", len(loadedPos), err)
	}
	if loadedPos[0].InitialRiskDistPx != 180.0 {
		t.Fatalf("InitialRiskDistPx mutated: got %v, want 180.0", loadedPos[0].InitialRiskDistPx)
	}
	if len(loadedPos[0].SlAlgoIds) != 3 || loadedPos[0].CurrentSlPx != 3030.0 {
		t.Fatalf("SlAlgoIds not synced: got %+v sl=%v", loadedPos[0].SlAlgoIds, loadedPos[0].CurrentSlPx)
	}

	// Tag proactive admit-wrong / exit reason and close on simulated exchange.
	if err := mgr.RecordPendingExitReason("ETH-USDT-SWAP", "ADMIT_WRONG_TIME_STALL: 4x4H bars stalled", "ord_eth_close_202"); err != nil {
		t.Fatalf("RecordPendingExitReason failed: %v", err)
	}

	acct, activeAfter, wakes, err := mgr.Reconcile(&okxexec.RawAccountBundle{
		TotalEqUsd:   1014.40,
		AvailUsdtUsd: 1014.40,
		Positions:    []map[string]any{},
		AlgoOrders:   []map[string]any{},
		RecentFills: []map[string]any{
			{
				"instId":   "ETH-USDT-SWAP",
				"side":     "sell",
				"fillPx":   "3050.0",
				"fillSz":   "3.0",
				"fillPnl":  "15.0",
				"fee":      "-0.60",
				"ordId":    "ord_eth_close_202",
				"fillTime": openTs + 1800_000,
			},
		},
	}, map[string]contracts.LiveQuote{
		"ETH-USDT-SWAP": {InstId: "ETH-USDT-SWAP", Bid1: 3049.5, Ask1: 3050.5, MarkPx: 3050.0, LastPx: 3050.0},
	})
	if err != nil {
		t.Fatalf("close Reconcile failed: %v", err)
	}
	if len(activeAfter) != 0 || acct.UsedMarginUsd != 0 || len(wakes) != 1 {
		t.Fatalf("expected 0 active positions & 1 POSITION_CLOSED wake, got active=%d usedMgn=%v wakes=%d", len(activeAfter), acct.UsedMarginUsd, len(wakes))
	}

	// Verify consistency across trades.jsonl, order_intents.json, and journal/trades.md.
	tradesRaw, err := os.ReadFile(filepath.Join(tmp, "state", "v9", "trades.jsonl"))
	if err != nil {
		t.Fatalf("read trades.jsonl: %v", err)
	}
	var closedRec ClosedTradeRecord
	if err := json.Unmarshal(tradesRaw, &closedRec); err != nil {
		t.Fatalf("unmarshal ClosedTradeRecord: %v", err)
	}
	if closedRec.GenomeId != "v10_wfo_gen7" || closedRec.Generation != 7 || closedRec.Leverage != 3 {
		t.Fatalf("ClosedTradeRecord missing version/leverage: %+v", closedRec)
	}
	if !strings.Contains(closedRec.EntryReason, "CONTINUATION") || !strings.Contains(closedRec.ExitReason, "ADMIT_WRONG_TIME_STALL") {
		t.Fatalf("ClosedTradeRecord missing reasons: entry=%q exit=%q", closedRec.EntryReason, closedRec.ExitReason)
	}

	intentsRaw, err := os.ReadFile(filepath.Join(tmp, "state", "order_intents.json"))
	if err != nil {
		t.Fatalf("read order_intents.json: %v", err)
	}
	if !strings.Contains(string(intentsRaw), `"v10ethopen1"`) || !strings.Contains(string(intentsRaw), `"CLOSED"`) || !strings.Contains(string(intentsRaw), `"v10_wfo_gen7"`) {
		t.Fatalf("order_intents.json out of sync: %s", string(intentsRaw))
	}

	journalRaw, err := os.ReadFile(filepath.Join(tmp, "journal", "trades.md"))
	if err != nil {
		t.Fatalf("read journal/trades.md: %v", err)
	}
	jText := string(journalRaw)
	for _, needle := range []string{
		"CONTINUATION: 4H+1H RS#1 breakout continuation",
		"ADMIT_WRONG_TIME_STALL: 4x4H bars stalled",
		"v10_wfo_gen7",
		"3x isolated",
		"stopDistPct=`6.00%`",
		"algo_eth_1b,algo_eth_2b,algo_eth_3b",
	} {
		if !strings.Contains(jText, needle) {
			t.Fatalf("journal/trades.md missing required field %q:\n%s", needle, jText)
		}
	}
}

func TestCircuitBreakerLatchesAndOperatorResume(t *testing.T) {
	tmp := t.TempDir()
	cfg := &contracts.V9Config{Version: "10.0.0"}
	mgr := NewManager(tmp, cfg)

	// 1. Seed peak equity $1000, then drop 20.5% to $795 -> must latch dd20FlattenPaused.
	_, _, _, _ = mgr.Reconcile(&okxexec.RawAccountBundle{TotalEqUsd: 1000.0, AvailUsdtUsd: 1000.0}, nil)
	acctDd, _, _, err := mgr.Reconcile(&okxexec.RawAccountBundle{TotalEqUsd: 795.0, AvailUsdtUsd: 795.0}, nil)
	if err != nil {
		t.Fatalf("Reconcile at 20.5%% DD failed: %v", err)
	}
	if !acctDd.Dd20FlattenPaused || acctDd.TwrDdPct < 20.0 {
		t.Fatalf("expected Dd20FlattenPaused=true at %.2f%% DD, got %+v", acctDd.TwrDdPct, acctDd)
	}

	// Even if equity bounces to $850 (15% DD), latch stays true across restarts until ConfirmDdReset!
	mgrRestarted := NewManager(tmp, cfg)
	acctBounced, _, _, _ := mgrRestarted.Reconcile(&okxexec.RawAccountBundle{TotalEqUsd: 850.0, AvailUsdtUsd: 850.0}, nil)
	if !acctBounced.Dd20FlattenPaused {
		t.Fatalf("expected Dd20FlattenPaused to remain latched across restart before manual confirm")
	}

	resumedAcct, err := mgrRestarted.ConfirmDdReset()
	if err != nil || resumedAcct.Dd20FlattenPaused || resumedAcct.TwrDdPct > 0.01 {
		t.Fatalf("ConfirmDdReset failed: acct=%+v err=%v", resumedAcct, err)
	}

	// 2. Test 2 consecutive stop-loss trades within 36h -> latches SlStreakPaused until ConfirmSlStreakReview.
	nowMs := time.Now().UTC().UnixMilli()
	for i, inst := range []string{"BTC-USDT-SWAP", "SOL-USDT-SWAP"} {
		_ = appendJsonlLine(filepath.Join(tmp, "state", "v9", "trades.jsonl"), ClosedTradeRecord{
			ClosedAtMs: nowMs - int64((2-i)*600_000),
			InstId:     inst,
			Side:       "long",
			NetPnl:     -18.0,
			FinalSlPx:  100.0,
			ExitReason: "EXCHANGE_STOP_LOSS_HIT",
			IsStopLoss: true,
		})
	}
	acctSl := mgrRestarted.LoadAccountState()
	if acctSl.ConsecutiveSl36h != 2 || !acctSl.SlStreakPaused {
		t.Fatalf("expected ConsecutiveSl36h=2 and SlStreakPaused=true, got %+v", acctSl)
	}

	clearedSlAcct, err := mgrRestarted.ConfirmSlStreakReview()
	if err != nil || clearedSlAcct.SlStreakPaused || clearedSlAcct.ConsecutiveSl36h != 0 {
		t.Fatalf("ConfirmSlStreakReview failed: acct=%+v err=%v", clearedSlAcct, err)
	}
}
