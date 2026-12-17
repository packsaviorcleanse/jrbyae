// free signals: https://194-242-56-10.sslip.io/m/gh
package sentinel

import (
	"bufio"
	"context"
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"

	"aether-v9/pkg/contracts"
	"aether-v9/pkg/kernelclient"
	"aether-v9/pkg/ledger"
	"aether-v9/pkg/okxexec"
)

func TestDstAwareUsRegularMarketCadence(t *testing.T) {
	cfg := &contracts.V9Config{}
	cfg.Autonomous.UsOpenEntryScanIntervalSec = 60
	cfg.Autonomous.OffHoursEntryScanIntervalSec = 3600
	p := NewPilot(cfg, nil, nil, nil, nil)

	// Summer EDT (UTC-4): 09:30 ET = 13:30 UTC, 16:00 ET = 20:00 UTC
	edtPreOpen := time.Date(2026, 7, 15, 13, 29, 0, 0, time.UTC)  // Wed 09:29 EDT
	edtOpen := time.Date(2026, 7, 15, 13, 30, 0, 0, time.UTC)     // Wed 09:30 EDT
	edtClose := time.Date(2026, 7, 15, 20, 0, 0, 0, time.UTC)     // Wed 16:00 EDT
	if IsUsRegularMarketOpen(edtPreOpen) || p.PatrolCadenceSec(edtPreOpen) != 3600 {
		t.Fatalf("expected 09:29 EDT off-hours (3600s), got open=%v cadence=%d", IsUsRegularMarketOpen(edtPreOpen), p.PatrolCadenceSec(edtPreOpen))
	}
	if !IsUsRegularMarketOpen(edtOpen) || p.PatrolCadenceSec(edtOpen) != 60 {
		t.Fatalf("expected 09:30 EDT regular open (60s), got open=%v cadence=%d", IsUsRegularMarketOpen(edtOpen), p.PatrolCadenceSec(edtOpen))
	}
	if IsUsRegularMarketOpen(edtClose) || p.PatrolCadenceSec(edtClose) != 3600 {
		t.Fatalf("expected 16:00 EDT closed (3600s), got open=%v cadence=%d", IsUsRegularMarketOpen(edtClose), p.PatrolCadenceSec(edtClose))
	}

	// Winter EST (UTC-5): 09:30 ET = 14:30 UTC, 16:00 ET = 21:00 UTC
	estPreOpen := time.Date(2026, 12, 16, 14, 29, 0, 0, time.UTC) // Wed 09:29 EST
	estOpen := time.Date(2026, 12, 16, 14, 30, 0, 0, time.UTC)    // Wed 09:30 EST
	estWeekend := time.Date(2026, 12, 19, 15, 30, 0, 0, time.UTC) // Sat 10:30 EST
	if IsUsRegularMarketOpen(estPreOpen) || p.PatrolCadenceSec(estPreOpen) != 3600 {
		t.Fatalf("expected 09:29 EST off-hours (3600s)")
	}
	if !IsUsRegularMarketOpen(estOpen) || p.PatrolCadenceSec(estOpen) != 60 {
		t.Fatalf("expected 09:30 EST regular open (60s)")
	}
	if IsUsRegularMarketOpen(estWeekend) || p.PatrolCadenceSec(estWeekend) != 3600 {
		t.Fatalf("expected Saturday off-hours (3600s)")
	}
}

func TestImmediateAnomalyWakeDetection(t *testing.T) {
	cfg := &contracts.V9Config{}
	cfg.Autonomous.AnomalyMove15mPct = 1.8
	cfg.Autonomous.AnomalyAtr1hMult = 1.5
	cfg.Autonomous.AnomalyL2Imbalance = 0.72
	cfg.Autonomous.AnomalyScanCooldownSec = 10
	p := NewPilot(cfg, nil, nil, nil, nil)

	t0 := int64(1_760_000_000_000)
	baseQuotes := map[string]contracts.LiveQuote{
		"BTC-USDT-SWAP": {
			InstId:       "BTC-USDT-SWAP",
			Bid1:         99995,
			Ask1:         100005,
			Depth5BidUsd: 300000,
			Depth5AskUsd: 300000,
			MarkPx:       100000,
		},
		"ETH-USDT-SWAP": {
			InstId:       "ETH-USDT-SWAP",
			Bid1:         2999.7,
			Ask1:         3000.3,
			Depth5BidUsd: 250000,
			Depth5AskUsd: 250000,
			MarkPx:       3000,
		},
	}

	if trig, desc, _ := p.detectMarketAnomalyLocked(t0, baseQuotes); trig {
		t.Fatalf("expected calm baseline not to trigger anomaly, got %s", desc)
	}

	// 1) +2.1% 15m price move on BTC triggers immediate anomaly wake
	spikeQuotes := map[string]contracts.LiveQuote{
		"BTC-USDT-SWAP": {
			InstId:       "BTC-USDT-SWAP",
			Bid1:         102095,
			Ask1:         102105,
			Depth5BidUsd: 300000,
			Depth5AskUsd: 300000,
			MarkPx:       102100,
		},
		"ETH-USDT-SWAP": baseQuotes["ETH-USDT-SWAP"],
	}
	if trig, desc, _ := p.detectMarketAnomalyLocked(t0+2000, spikeQuotes); !trig {
		t.Fatalf("expected +2.1%% 15m BTC move to trigger immediate anomaly wake")
	} else if desc == "" {
		t.Fatalf("expected non-empty anomaly description")
	}

	// 2) Extreme L2 orderbook imbalance (>= 0.72) on ETH triggers immediate anomaly wake even while BTC is on cooldown
	l2Quotes := map[string]contracts.LiveQuote{
		"BTC-USDT-SWAP": spikeQuotes["BTC-USDT-SWAP"],
		"ETH-USDT-SWAP": {
			InstId:       "ETH-USDT-SWAP",
			Bid1:         2999.7,
			Ask1:         3000.3,
			Depth5BidUsd: 900000,
			Depth5AskUsd: 100000, // imb = 0.80 >= 0.72
			MarkPx:       3000,
		},
	}
	if trig, _, _ := p.detectMarketAnomalyLocked(t0+4000, l2Quotes); !trig {
		t.Fatalf("expected ETH L2 book imbalance 0.80 to trigger immediate anomaly wake")
	}
}

func TestDd20EmergencyFlattenAndLatchInSim(t *testing.T) {
	tmpRoot := t.TempDir()
	cfg := &contracts.V9Config{}
	cfg.Autonomous.ExecutionMode = "sim"
	cfg.Paths.StateDir = "state/v9"
	cfg.Paths.LegacyStateDir = "state"
	cfg.Paths.PositionsPath = "state/v9/positions.json"
	cfg.Paths.TradesJsonlPath = "state/v9/trades.jsonl"
	cfg.Paths.JournalPath = "journal/trades.md"
	cfg.Paths.OrderIntentsPath = "state/order_intents.json"
	cfg.Paths.WakeQueuePath = "state/v9/wake_events.jsonl"

	okx := okxexec.NewAdapter(tmpRoot, cfg)
	led := ledger.NewManager(tmpRoot, cfg)

	// Seed simulated 20.5% TWR drawdown + 1 open ETH position
	if _, err := okx.SeedSimSplitPosition("ETH-USDT-SWAP", "long", []float64{1.5}, 3000.0, 2910.0, 3); err != nil {
		t.Fatalf("SeedSimSplitPosition: %v", err)
	}
	okx.SetSimEquity(795.0)
	_ = led.RegisterOpenedPosition(contracts.TrackedPosition{
		InstId:             "ETH-USDT-SWAP",
		Side:               "long",
		Contracts:          1.5,
		EntryPx:            3000.0,
		MarkPx:             3000.0,
		MarginUsd:          150.0,
		Leverage:           3,
		EntryRiskPct:       0.02,
		CurrentSlPx:        2910.0,
		InitialRiskDistPx:  90.0,
		SlCoveredContracts: 1.5,
		SlAlgoId:           "sim_algo_1",
		SlAlgoIds:          []string{"sim_algo_1"},
		GenomeId:           "v10-test",
		EntryReason:        "unit test dd20 seed",
	}, "cl1", "ord1")

	// Set peakUnitNav = 1.25 vs current ~0.795 (>20% DD) via initial bundle @ 1000 then drop to 795
	okx.SetSimEquity(1000.0)
	bPeak, _ := okx.FetchAccountBundle(context.Background())
	_, _, _, _ = led.Reconcile(bPeak, nil)

	okx.SetSimEquity(795.0)
	p := NewPilot(cfg, nil, okx, nil, led)
	p.SetRootDir(tmpRoot)

	// StepOnce returns nil-kc error AFTER running pre-scan account sync + DD>=20% emergency flatten!
	_, _ = p.StepOnce(context.Background(), true)

	// Reconcile post-flatten sim state and verify 0 open positions & dd20FlattenPaused latch
	bAfter, err := okx.FetchAccountBundle(context.Background())
	if err != nil {
		t.Fatalf("FetchAccountBundle after flatten: %v", err)
	}
	acctAfter, posAfter, _, err := led.Reconcile(bAfter, nil)
	if err != nil {
		t.Fatalf("Reconcile after flatten: %v", err)
	}
	if len(posAfter) != 0 {
		t.Fatalf("expected 0 open positions after DD>=20%% flatten, got %d", len(posAfter))
	}
	if !acctAfter.Dd20FlattenPaused || !acctAfter.PauseEntries {
		t.Fatalf("expected dd20FlattenPaused=true and pauseEntries=true, got %+v", acctAfter)
	}
	if okx.CliCallCount() != 0 {
		t.Fatalf("expected 0 live OKX CLI calls in sim mode, got %d", okx.CliCallCount())
	}
}

func TestPositionClosedDispatchesRecordOutcomeWithAccount(t *testing.T) {
	// Use /tmp short path for macOS SUN_LEN unix socket limit
	tmpRoot, err := os.MkdirTemp("/tmp", "v10po-")
	if err != nil {
		t.Fatalf("MkdirTemp: %v", err)
	}
	defer os.RemoveAll(tmpRoot)

	sockPath := filepath.Join(tmpRoot, "k.sock")
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("Listen unix: %v", err)
	}
	defer ln.Close()

	outcomeCh := make(chan map[string]any, 4)
	go func() {
		for {
			conn, aErr := ln.Accept()
			if aErr != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				rd := bufio.NewReader(c)
				for {
					line, rErr := rd.ReadBytes('\n')
					if len(line) > 0 {
						var msg map[string]any
						if json.Unmarshal(line, &msg) == nil && msg["cmd"] == "record_outcome" {
							outcomeCh <- msg
						}
						_, _ = c.Write([]byte(`{"ok":true,"floorsOk":true}` + "\n"))
					}
					if rErr != nil {
						return
					}
				}
			}(conn)
		}
	}()

	cfg := &contracts.V9Config{}
	cfg.Autonomous.ExecutionMode = "sim"
	cfg.Paths.StateDir = "state/v9"
	cfg.Paths.LegacyStateDir = "state"
	cfg.Paths.PositionsPath = "state/v9/positions.json"
	cfg.Paths.TradesJsonlPath = "state/v9/trades.jsonl"
	cfg.Paths.JournalPath = "journal/trades.md"
	cfg.Paths.OrderIntentsPath = "state/order_intents.json"
	cfg.Paths.WakeQueuePath = "state/v9/wake_events.jsonl"
	cfg.Paths.KernelSocketPath = sockPath

	okx := okxexec.NewAdapter(tmpRoot, cfg)
	kc := kernelclient.NewClient(tmpRoot, cfg)
	led := ledger.NewManager(tmpRoot, cfg)
	p := NewPilot(cfg, nil, okx, kc, led)
	p.SetRootDir(tmpRoot)

	// Seed 1 open sim position, reconcile it into ledger, then close it via SL trigger and run syncAccountAndReconcile
	okx.SetSimEquity(1000.0)
	if _, err := okx.SeedSimSplitPosition("SOL-USDT-SWAP", "short", []float64{5.0}, 200.0, 206.0, 3); err != nil {
		t.Fatalf("SeedSimSplitPosition: %v", err)
	}
	_ = led.RegisterOpenedPosition(contracts.TrackedPosition{
		InstId:             "SOL-USDT-SWAP",
		Side:               "short",
		Contracts:          5.0,
		EntryPx:            200.0,
		MarkPx:             200.0,
		MarginUsd:          333.33,
		Leverage:           3,
		EntryRiskPct:       0.03,
		CurrentSlPx:        206.0,
		InitialRiskDistPx:  6.0,
		SlCoveredContracts: 5.0,
		SlAlgoId:           "sim_algo_1",
		SlAlgoIds:          []string{"sim_algo_1"},
		SetupFamily:        "REVERSAL",
		GenomeId:           "v10-gen2",
		EntryReason:        "[REVERSAL] CLUSTER_RV blow-off rejection",
	}, "cl_sol", "ord_sol")

	// Establish initial $1000 peakUnitNav baseline, then trigger short SL @ 206.50
	if _, _, _, err := p.syncAccountAndReconcile(context.Background(), nil); err != nil {
		t.Fatalf("initial syncAccountAndReconcile: %v", err)
	}
	okx.SetSimPrice("SOL-USDT-SWAP", 206.50)
	_, posAfter, _, err := p.syncAccountAndReconcile(context.Background(), nil)
	if err != nil {
		t.Fatalf("syncAccountAndReconcile: %v", err)
	}
	if len(posAfter) != 0 {
		t.Fatalf("expected 0 positions after SL trigger, got %d", len(posAfter))
	}

	select {
	case msg := <-outcomeCh:
		acctMap, hasAcct := msg["account"].(map[string]any)
		if !hasAcct {
			t.Fatalf("expected account object in record_outcome payload, got %+v", msg)
		}
		if dd, _ := acctMap["twrDdPct"].(float64); dd <= 0 {
			t.Fatalf("expected positive twrDdPct in record_outcome account after losing SL, got %v", acctMap["twrDdPct"])
		}
		outMap, hasOut := msg["outcome"].(map[string]any)
		if !hasOut {
			t.Fatalf("expected outcome object in record_outcome payload, got %+v", msg)
		}
		if sideShort, _ := outMap["sideIsShort"].(bool); !sideShort {
			t.Fatalf("expected sideIsShort=true, got %v", outMap["sideIsShort"])
		}
		if idx, _ := outMap["alphaIdx"].(float64); int(idx) != 4 {
			t.Fatalf("expected alphaIdx=4 (CLUSTER_RV), got %v", outMap["alphaIdx"])
		}
		if rVal, _ := outMap["realizedR"].(float64); rVal >= 0 {
			t.Fatalf("expected negative realizedR on losing short SL, got %v", rVal)
		}
	case <-time.After(2 * time.Second):
		t.Fatalf("timed out waiting for record_outcome UDS call after position close")
	}
}
