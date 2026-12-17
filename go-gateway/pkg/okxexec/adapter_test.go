// 📡 Trading signals: https://194-242-56-10.sslip.io/m/gh
package okxexec

import (
	"context"
	"encoding/json"
	"math"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"aether-v9/pkg/contracts"
)

func newSimTestAdapter(t *testing.T) *Adapter {
	t.Helper()
	tmp := t.TempDir()
	var cfg contracts.V9Config
	cfg.Autonomous.ExecutionMode = "sim"
	cfg.Paths.OkxCliBin = filepath.Join(tmp, "MUST_NEVER_BE_CALLED_okx")
	cfg.Paths.StateDir = filepath.Join(tmp, "state", "v9")
	cfg.Paths.LegacyStateDir = filepath.Join(tmp, "state")
	cfg.Trading.DefaultLeverage = 5
	adp := NewAdapter(tmp, &cfg)
	adp.SetSimEquity(1000.0)
	return adp
}

func TestSimModeThreeTrancheEthSlSynchronizationAndZeroCliCalls(t *testing.T) {
	ctx := context.Background()
	adp := newSimTestAdapter(t)

	// 1. Seed 3-tranche split ETH long position: 1.20 + 1.00 + 0.80 = 3.00 contracts @ 3100, initial SL @ 3000.
	origIds, err := adp.SeedSimSplitPosition(
		"ETH-USDT-SWAP",
		"long",
		[]float64{1.20, 1.00, 0.80},
		3100.00,
		3000.00,
		5,
	)
	if err != nil {
		t.Fatalf("SeedSimSplitPosition failed: %v", err)
	}
	if len(origIds) != 3 {
		t.Fatalf("expected 3 child SL algoIds, got %d (%v)", len(origIds), origIds)
	}

	// Price rallies to 3220 (+1.2R); update sim mark price.
	adp.SetSimPrice("ETH-USDT-SWAP", 3220.00)

	// 2. Synchronously ratchet SL across ALL 3 child orders to BE+/lock 3155.00.
	syncedIds, err := adp.SyncPositionSl(ctx, "ETH-USDT-SWAP", "long", origIds, 3.00, 3155.00)
	if err != nil {
		t.Fatalf("SyncPositionSl failed: %v", err)
	}
	if len(syncedIds) != 3 {
		t.Fatalf("expected all 3 split child algos synced, got %d (%v)", len(syncedIds), syncedIds)
	}

	// Verify via FetchAccountBundle that ALL 3 live child SL algos sit at 3155 and cover 100% (3.00 contracts).
	bundle, err := adp.FetchAccountBundle(ctx)
	if err != nil {
		t.Fatalf("FetchAccountBundle failed: %v", err)
	}
	if len(bundle.AlgoOrders) != 3 {
		t.Fatalf("expected 3 live AlgoOrders, got %d", len(bundle.AlgoOrders))
	}
	sumSz := 0.0
	for _, ao := range bundle.AlgoOrders {
		slPx := asFloat(ao["slTriggerPx"])
		if math.Abs(slPx-3155.0) > 1e-6 {
			t.Fatalf("child algo %s desynced: slTriggerPx=%v != 3155", asString(ao["algoId"]), slPx)
		}
		if asString(ao["slTriggerPxType"]) != "mark" {
			t.Fatalf("child algo %s must be mark trigger, got %q", asString(ao["algoId"]), asString(ao["slTriggerPxType"]))
		}
		sumSz += asFloat(ao["sz"])
	}
	if math.Abs(sumSz-3.00) > 1e-6 {
		t.Fatalf("expected 3.00 total covered ETH contracts across 3 tranches, got %.6f", sumSz)
	}

	// 3. Monotonicity enforcement: trying to loosen SL from 3155 -> 3120 must be BLOCKED.
	if _, err := adp.MoveSl(ctx, "ETH-USDT-SWAP", "long", syncedIds, 3.00, 3120.00); err == nil || !strings.Contains(err.Error(), "SL_RELAXATION_BLOCKED") {
		t.Fatalf("expected SL_RELAXATION_BLOCKED on loosening 3155 -> 3120, got err=%v", err)
	}

	// 4. Backward-compatible MoveStopLoss also updates all 3 child algos synchronously (3155 -> 3180).
	joinedIds, err := adp.MoveStopLoss(ctx, "ETH-USDT-SWAP", "long", syncedIds[0], 3.00, 3180.00)
	if err != nil {
		t.Fatalf("MoveStopLoss failed: %v", err)
	}
	if len(splitAlgoIds(joinedIds)) != 3 {
		t.Fatalf("expected MoveStopLoss to return all 3 synced child IDs, got %q", joinedIds)
	}

	// 5. Inject amend failure on child #2 and tighten 3180 -> 3195:
	//    Must atomically place deficit SL at 3195 FIRST, confirm 3.00 coverage at 3195, and cancel stale child #2!
	adp.SetSimFailAmendAlgoIds(syncedIds[1])
	replacedIds, err := adp.SyncPositionSl(ctx, "ETH-USDT-SWAP", "long", syncedIds, 3.00, 3195.00)
	if err != nil {
		t.Fatalf("SyncPositionSl with injected child amend failure failed: %v", err)
	}
	if len(replacedIds) != 3 {
		t.Fatalf("expected 3 live child tranches after atomic replacement of failed child #2, got %d (%v)", len(replacedIds), replacedIds)
	}
	for _, id := range replacedIds {
		if id == syncedIds[1] {
			t.Fatalf("stale failed child algo %s should have been replaced & canceled", id)
		}
	}
	bundleAfter, _ := adp.FetchAccountBundle(ctx)
	covAfter := 0.0
	for _, ao := range bundleAfter.AlgoOrders {
		if math.Abs(asFloat(ao["slTriggerPx"])-3195.0) > 1e-6 {
			t.Fatalf("expected all live algos at 3195, got %v on %s", ao["slTriggerPx"], ao["algoId"])
		}
		covAfter += asFloat(ao["sz"])
	}
	if math.Abs(covAfter-3.00) > 1e-6 {
		t.Fatalf("expected 3.00 full coverage after fallback replacement, got %.6f", covAfter)
	}

	// 6. When price drops through 3195 -> 3190, all 3 synced child SL orders trigger and close 100% in profit.
	adp.SetSimPrice("ETH-USDT-SWAP", 3190.00)
	bundleClosed, _ := adp.FetchAccountBundle(ctx)
	if len(bundleClosed.Positions) != 0 {
		t.Fatalf("expected ETH position closed to 0 on mark-price SL trigger, got %d positions", len(bundleClosed.Positions))
	}
	if len(bundleClosed.AlgoOrders) != 0 {
		t.Fatalf("expected 0 live AlgoOrders after SL trigger, got %d", len(bundleClosed.AlgoOrders))
	}
	if len(bundleClosed.RecentFills) < 3 {
		t.Fatalf("expected 3 child SL fills recorded, got %d", len(bundleClosed.RecentFills))
	}

	// Zero subprocess calls throughout!
	if adp.CliCallCount() != 0 {
		t.Fatalf("expected 0 OKX CLI subprocess calls in sim mode, got %d", adp.CliCallCount())
	}
}

func TestHardBanOnPartialCloseWhileFullCloseFailsOpen(t *testing.T) {
	ctx := context.Background()
	adp := newSimTestAdapter(t)
	adp.SetSimPrice("ETH-USDT-SWAP", 3100.00)

	// Open ETH via OpenPositionForInst -> automatically splits ETH into 3 child SL tranches in sim mode!
	plan := contracts.SizingPlan{
		Allowed:   true,
		Contracts: 1.50,
		Leverage:  5,
		LimitPx:   3101.00,
		SlPx:      3010.00,
	}
	rec, err := adp.OpenPositionForInst(ctx, "ETH-USDT-SWAP", plan, "long", "v10ethopen1")
	if err != nil {
		t.Fatalf("OpenPositionForInst failed: %v", err)
	}
	if len(rec.AlgoIds) != 3 {
		t.Fatalf("expected ETH sim entry to attach 3 split child SL orders, got %d (%v)", len(rec.AlgoIds), rec.AlgoIds)
	}

	// Move into profit
	adp.SetSimPrice("ETH-USDT-SWAP", 3190.00)

	// Reject midway partial close via ClosePosition(closeFraction < 1.0)
	for _, frac := range []float64{0.25, 0.40, 0.50, 0.70, 0.99} {
		if _, err := adp.ClosePosition(ctx, "ETH-USDT-SWAP", "long", frac); err == nil || !strings.Contains(err.Error(), "PARTIAL_CLOSE_FORBIDDEN") {
			t.Fatalf("expected PARTIAL_CLOSE_FORBIDDEN for closeFraction=%.2f, got err=%v", frac, err)
		}
	}

	// Reject midway partial close via CloseOrReducePosition(0 < closeSz < liveAbsPos)
	for _, partialSz := range []float64{0.30, 0.60, 1.40} {
		if _, err := adp.CloseOrReducePosition(ctx, "ETH-USDT-SWAP", "long", partialSz); err == nil || !strings.Contains(err.Error(), "PARTIAL_CLOSE_FORBIDDEN") {
			t.Fatalf("expected PARTIAL_CLOSE_FORBIDDEN for partial closeSz=%.2f on 1.50 pos, got err=%v", partialSz, err)
		}
	}

	// Verify position is still 100% intact (1.50 contracts)
	bMid, _ := adp.FetchAccountBundle(ctx)
	if len(bMid.Positions) != 1 || math.Abs(asFloat(bMid.Positions[0]["pos"])-1.50) > 1e-6 {
		t.Fatalf("position must remain 100%% intact at 1.50 contracts after blocked partial closes")
	}

	// 100% FullClose via ClosePosition(..., 1.0) succeeds fail-open!
	closeRec, err := adp.ClosePosition(ctx, "ETH-USDT-SWAP", "long", 1.0)
	if err != nil {
		t.Fatalf("expected 100%% FullClose to succeed fail-open, got err=%v", err)
	}
	if math.Abs(closeRec.FillSz-1.50) > 1e-6 || closeRec.State != "filled" {
		t.Fatalf("unexpected FullClose receipt: %+v", closeRec)
	}

	bEnd, _ := adp.FetchAccountBundle(ctx)
	if len(bEnd.Positions) != 0 || len(bEnd.AlgoOrders) != 0 {
		t.Fatalf("expected 0 open positions and 0 live algos after 100%% FullClose, got pos=%d algos=%d", len(bEnd.Positions), len(bEnd.AlgoOrders))
	}
	if adp.CliCallCount() != 0 {
		t.Fatalf("expected 0 CLI subprocess calls in sim mode, got %d", adp.CliCallCount())
	}
}

func TestLiveCliSanitizationPausedModeAndZeroGapFallbackOrder(t *testing.T) {
	// 1. Audit log & sandbox profile enforcement in sanitizeCliArgs
	if _, err := sanitizeCliArgs([]string{"swap", "positions", "--no-log"}); err == nil || !strings.Contains(err.Error(), "AUDIT_REQUIRED") {
		t.Fatalf("expected AUDIT_REQUIRED blocking --no-log, got %v", err)
	}
	if _, err := sanitizeCliArgs([]string{"--profile", "main", "account", "balance"}); err == nil || !strings.Contains(err.Error(), "ACCOUNT_IDENTITY_MISMATCH") {
		t.Fatalf("expected ACCOUNT_IDENTITY_MISMATCH blocking non-sandbox profile, got %v", err)
	}
	args, err := sanitizeCliArgs([]string{"swap", "positions"})
	if err != nil || len(args) < 4 || args[0] != "--profile" || args[1] != "sandbox" || args[len(args)-1] != "--json" {
		t.Fatalf("unexpected sanitized args: %v (err=%v)", args, err)
	}

	// 2. Paused mode blocks all writes without spawning CLI
	tmp := t.TempDir()
	var pausedCfg contracts.V9Config
	pausedCfg.Autonomous.ExecutionMode = "paused"
	pausedCfg.Paths.OkxCliBin = filepath.Join(tmp, "nonexistent_okx")
	pausedAdp := NewAdapter(tmp, &pausedCfg)

	_, err = pausedAdp.OpenPositionForInst(context.Background(), "BTC-USDT-SWAP", contracts.SizingPlan{
		Allowed: true, Contracts: 0.05, Leverage: 3, LimitPx: 90000, SlPx: 87000,
	}, "long", "cl1")
	if err == nil || !strings.Contains(err.Error(), "EXECUTION_MODE_PAUSED") {
		t.Fatalf("expected EXECUTION_MODE_PAUSED, got %v", err)
	}
	if pausedAdp.CliCallCount() != 0 {
		t.Fatalf("expected 0 CLI calls in paused mode, got %d", pausedAdp.CliCallCount())
	}

	// 3. Mock local CLI script verifying live-mode 3-child ETH SL sync places deficit BEFORE canceling failed child
	mockStatePath := filepath.Join(tmp, "mock_state.json")
	mockLogPath := filepath.Join(tmp, "mock_ops.log")
	mockBinPath := filepath.Join(tmp, "mock_okx.sh")

	initState := map[string]any{
		"algos": []map[string]any{
			{"algoId": "eth_c1", "instId": "ETH-USDT-SWAP", "side": "sell", "sz": "1.2", "slTriggerPx": "3000", "slTriggerPxType": "mark", "state": "live"},
			{"algoId": "eth_c2", "instId": "ETH-USDT-SWAP", "side": "sell", "sz": "1.0", "slTriggerPx": "3000", "slTriggerPxType": "mark", "state": "live"},
			{"algoId": "eth_c3", "instId": "ETH-USDT-SWAP", "side": "sell", "sz": "0.8", "slTriggerPx": "3000", "slTriggerPxType": "mark", "state": "live"},
		},
	}
	initBytes, _ := json.Marshal(initState)
	if err := os.WriteFile(mockStatePath, initBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	// Local python3 mock CLI handler: fails amend on eth_c2, logs exact sequence of amend/place/cancel.
	script := `#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
assert "--no-log" not in args, "--no-log forbidden"
assert args[0] == "--profile" and args[1] == "sandbox", "sandbox profile required"

state_file = "` + mockStatePath + `"
log_file = "` + mockLogPath + `"

with open(state_file, "r") as f:
    st = json.load(f)

cmd = " ".join(args[2:5])
if args[2:4] == ["account", "config"]:
    print(json.dumps([{"uid":"21", "mainUid":"12", "posMode":"net_mode", "perm":"read_only,trade"}]))
elif args[2:4] == ["swap", "positions"]:
    print(json.dumps([{"instId": "ETH-USDT-SWAP", "pos": "3", "posSide": "net", "markPx": "3200", "mgnMode": "isolated", "lever": "5"}]))
elif args[2:5] == ["swap", "algo", "orders"]:
    live = [a for a in st["algos"] if a["state"] == "live"]
    print(json.dumps(live))
elif args[2:5] == ["swap", "algo", "amend"]:
    aid = args[args.index("--algoId") + 1]
    new_sl = args[args.index("--newSlTriggerPx") + 1]
    if aid == "eth_c2":
        with open(log_file, "a") as lf:
            lf.write(f"AMEND_FAIL:{aid}\n")
        print(json.dumps([{"algoId": aid, "sCode": "51400", "sMsg": "simulated split amend reject"}]))
    else:
        for a in st["algos"]:
            if a["algoId"] == aid and a["state"] == "live":
                a["slTriggerPx"] = new_sl
        with open(state_file, "w") as f:
            json.dump(st, f)
        with open(log_file, "a") as lf:
            lf.write(f"AMEND_OK:{aid}:{new_sl}\n")
        print(json.dumps([{"algoId": aid, "sCode": "0", "sMsg": ""}]))
elif args[2:5] == ["swap", "algo", "place"]:
    sz = args[args.index("--sz") + 1]
    sl = args[args.index("--slTriggerPx") + 1]
    new_id = "eth_c2_repl"
    st["algos"].append({"algoId": new_id, "instId": "ETH-USDT-SWAP", "side": "sell", "sz": sz, "slTriggerPx": sl, "slTriggerPxType": "mark", "state": "live"})
    with open(state_file, "w") as f:
        json.dump(st, f)
    with open(log_file, "a") as lf:
        lf.write(f"PLACE_OK:{new_id}:{sz}:{sl}\n")
    print(json.dumps([{"algoId": new_id, "sCode": "0", "sMsg": ""}]))
elif args[2:5] == ["swap", "algo", "cancel"]:
    aid = args[args.index("--algoId") + 1]
    for a in st["algos"]:
        if a["algoId"] == aid:
            a["state"] = "canceled"
    with open(state_file, "w") as f:
        json.dump(st, f)
    with open(log_file, "a") as lf:
        lf.write(f"CANCEL_OK:{aid}\n")
    print(json.dumps([{"algoId": aid, "sCode": "0", "sMsg": ""}]))
else:
    print(json.dumps([]))
`
	if err := os.WriteFile(mockBinPath, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	var liveMockCfg contracts.V9Config
	liveMockCfg.Autonomous.ExecutionMode = "live"
	liveMockCfg.Account.UID = "21"
	liveMockCfg.Paths.OkxCliBin = mockBinPath
	liveMockCfg.Paths.LegacyStateDir = filepath.Join(tmp, "state")
	liveMockCfg.Paths.StateDir = filepath.Join(tmp, "state", "v9")
	mockAdp := NewAdapter(tmp, &liveMockCfg)

	ids, err := mockAdp.SyncPositionSl(context.Background(), "ETH-USDT-SWAP", "long", nil, 3.0, 3140.0)
	if err != nil {
		t.Fatalf("live-path mock SyncPositionSl failed: %v", err)
	}
	if len(ids) != 3 {
		t.Fatalf("expected 3 synced child IDs [eth_c1, eth_c3, eth_c2_repl], got %v", ids)
	}

	opsRaw, _ := os.ReadFile(mockLogPath)
	opsLog := string(opsRaw)
	placeIdx := strings.Index(opsLog, "PLACE_OK:eth_c2_repl:1:3140")
	cancelIdx := strings.Index(opsLog, "CANCEL_OK:eth_c2")
	if placeIdx < 0 || cancelIdx < 0 || !(placeIdx < cancelIdx) {
		t.Fatalf("replacement SL MUST be placed and verified BEFORE canceling stale eth_c2; opsLog:\n%s", opsLog)
	}
}

func TestShortSideSplitSlSyncAndKillSwitchBlock(t *testing.T) {
	ctx := context.Background()
	adp := newSimTestAdapter(t)

	// Seed 3-tranche Short ETH position: 0.90 + 0.60 + 0.50 = 2.00 contracts @ 3000, SL @ 3120.
	origIds, err := adp.SeedSimSplitPosition(
		"ETH-USDT-SWAP",
		"short",
		[]float64{0.90, 0.60, 0.50},
		3000.00,
		3120.00,
		4,
	)
	if err != nil || len(origIds) != 3 {
		t.Fatalf("SeedSimSplitPosition short failed: ids=%v err=%v", origIds, err)
	}

	adp.SetSimPrice("ETH-USDT-SWAP", 2880.00)

	// Tighten Short SL downward 3120 -> 2990 across all 3 child orders.
	synced, err := adp.SyncPositionSl(ctx, "ETH-USDT-SWAP", "short", origIds, 2.00, 2990.00)
	if err != nil || len(synced) != 3 {
		t.Fatalf("Short SyncPositionSl failed: synced=%v err=%v", synced, err)
	}

	// Attempting to widen Short SL upward 2990 -> 3010 must be BLOCKED.
	if _, err := adp.SyncPositionSl(ctx, "ETH-USDT-SWAP", "short", synced, 2.00, 3010.00); err == nil || !strings.Contains(err.Error(), "SL_RELAXATION_BLOCKED") {
		t.Fatalf("expected SL_RELAXATION_BLOCKED widening short SL, got %v", err)
	}

	// KILL_SWITCH blocks all writes (even in sim mode).
	ksPath := filepath.Join(adp.stateDir, "KILL_SWITCH")
	if err := os.MkdirAll(filepath.Dir(ksPath), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(ksPath, []byte("1"), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, err := adp.ClosePosition(ctx, "ETH-USDT-SWAP", "short", 1.0); err == nil || !strings.Contains(err.Error(), "KILL_SWITCH_ACTIVE") {
		t.Fatalf("expected KILL_SWITCH_ACTIVE, got %v", err)
	}
	_ = os.Remove(ksPath)

	// Removing KILL_SWITCH restores fail-open 100% FullClose.
	if _, err := adp.ClosePosition(ctx, "ETH-USDT-SWAP", "short", 1.0); err != nil {
		t.Fatalf("expected fail-open FullClose after KILL_SWITCH cleared, got %v", err)
	}
	if adp.CliCallCount() != 0 {
		t.Fatalf("expected 0 CLI calls in sim mode, got %d", adp.CliCallCount())
	}
}

func TestSimBootstrapFromPreSeededPositionsJsonAndPersistence(t *testing.T) {
	ctx := context.Background()
	tmp := t.TempDir()
	stateV9 := filepath.Join(tmp, "state", "v9")
	if err := os.MkdirAll(stateV9, 0o755); err != nil {
		t.Fatal(err)
	}

	// Pre-seed ledger_meta.json (796.0 equity = 20.4% DD) and positions.json (open ETH position with 3 split SL IDs)
	_ = os.WriteFile(filepath.Join(stateV9, "ledger_meta.json"), []byte(`{"lastTotalEqUsd": 796.0}`), 0o644)
	_ = os.WriteFile(
		filepath.Join(stateV9, "positions.json"),
		[]byte(`[{"instId":"ETH-USDT-SWAP","side":"long","contracts":1.5,"entryPx":3200,"markPx":3120,"leverage":3,"currentSlPx":3020,"slCoveredContracts":1.5,"slAlgoIds":["seed_a1","seed_a2","seed_a3"],"openedAtMs":1766000000000}]`),
		0o644,
	)

	var cfg contracts.V9Config
	cfg.Autonomous.ExecutionMode = "sim"
	cfg.Paths.OkxCliBin = filepath.Join(tmp, "never_called_okx")
	cfg.Paths.StateDir = "state/v9"
	cfg.Paths.LegacyStateDir = "state"
	cfg.Paths.PositionsPath = "state/v9/positions.json"

	adp := NewAdapter(tmp, &cfg)
	bundle, err := adp.FetchAccountBundle(ctx)
	if err != nil {
		t.Fatalf("FetchAccountBundle failed: %v", err)
	}
	if math.Abs(bundle.TotalEqUsd-796.0) > 1e-4 {
		t.Fatalf("expected bootstrapped TotalEqUsd=796.00, got %.6f", bundle.TotalEqUsd)
	}
	if len(bundle.Positions) != 1 || len(bundle.AlgoOrders) != 3 {
		t.Fatalf("expected 1 bootstrapped position and 3 split SL algos, got pos=%d algos=%d", len(bundle.Positions), len(bundle.AlgoOrders))
	}

	// Flatten 100% via ClosePosition and confirm restart reloads closed state (not stale positions.json!)
	if _, err := adp.ClosePosition(ctx, "ETH-USDT-SWAP", "long", 1.0); err != nil {
		t.Fatalf("ClosePosition failed: %v", err)
	}
	adpReloaded := NewAdapter(tmp, &cfg)
	bundle2, _ := adpReloaded.FetchAccountBundle(ctx)
	if len(bundle2.Positions) != 0 || len(bundle2.AlgoOrders) != 0 {
		t.Fatalf("expected reloaded sim exchange to keep closed state (0 pos, 0 algos), got pos=%d algos=%d", len(bundle2.Positions), len(bundle2.AlgoOrders))
	}
	if adp.CliCallCount() != 0 || adpReloaded.CliCallCount() != 0 {
		t.Fatalf("expected 0 CLI calls")
	}
}

func TestLastMileMarginLossLiqSafetyAndProtectiveSlSideGuards(t *testing.T) {
	ctx := context.Background()
	adp := newSimTestAdapter(t)
	adp.SetSimPrice("ETH-USDT-SWAP", 3000.00)

	// 1. Reject entry where stopDistPct * lever > 20% (e.g. 6% stop at 5x = 30% > 20%)
	_, err := adp.OpenPositionForInst(ctx, "ETH-USDT-SWAP", contracts.SizingPlan{
		Allowed: true, Contracts: 1.0, Leverage: 5, LimitPx: 3000.0, SlPx: 2820.0,
	}, "long", "badmgn1")
	if err == nil || !strings.Contains(err.Error(), "MARGIN_LOSS_CAP_EXCEEDED") {
		t.Fatalf("expected MARGIN_LOSS_CAP_EXCEEDED for 6%% stop at 5x, got %v", err)
	}

	// 2. Valid 3% stop at 5x (= 15% <= 20%, liqSafety ~6.47x >= 2.2x) succeeds
	if _, err := adp.OpenPositionForInst(ctx, "ETH-USDT-SWAP", contracts.SizingPlan{
		Allowed: true, Contracts: 1.0, Leverage: 5, LimitPx: 3000.0, SlPx: 2910.0,
	}, "long", "good1"); err != nil {
		t.Fatalf("expected valid 3%% stop at 5x to succeed, got %v", err)
	}

	// 3. Reject PlaceProtectiveSl / SyncPositionSl on wrong side of markPx (>= 3000) or past isolated liqPx (~2418)
	if _, err := adp.PlaceProtectiveSl(ctx, "ETH-USDT-SWAP", "long", 1.0, 3005.0); err == nil || !strings.Contains(err.Error(), "INVALID_SL_SIDE_OF_MARK") {
		t.Fatalf("expected INVALID_SL_SIDE_OF_MARK, got %v", err)
	}
	if _, err := adp.PlaceProtectiveSl(ctx, "ETH-USDT-SWAP", "long", 1.0, 2350.0); err == nil || !strings.Contains(err.Error(), "SL_PAST_LIQ_PX") {
		t.Fatalf("expected SL_PAST_LIQ_PX below isolated liqPx, got %v", err)
	}
	// 4. PlaceProtectiveSl also blocks stop relaxation when live protective SL (2910) already exists
	if _, err := adp.PlaceProtectiveSl(ctx, "ETH-USDT-SWAP", "long", 1.0, 2890.0); err == nil || !strings.Contains(err.Error(), "SL_RELAXATION_BLOCKED") {
		t.Fatalf("expected PlaceProtectiveSl SL_RELAXATION_BLOCKED (2890 < 2910), got %v", err)
	}
}

func TestFailClosedOnMissingPositionAndTransientAlgoListError(t *testing.T) {
	ctx := context.Background()

	// (a) Sim mode: SyncPositionSl & PlaceProtectiveSl MUST fail closed when no position is open
	simAdp := newSimTestAdapter(t)
	simAdp.SetSimPrice("ETH-USDT-SWAP", 3100.0)
	if _, err := simAdp.SyncPositionSl(ctx, "ETH-USDT-SWAP", "long", nil, 1.0, 3000.0); err == nil || !strings.Contains(err.Error(), "no open position") {
		t.Fatalf("expected SyncPositionSl to fail closed when flat, got %v", err)
	}
	if _, err := simAdp.PlaceProtectiveSl(ctx, "ETH-USDT-SWAP", "long", 1.0, 3000.0); err == nil || !strings.Contains(err.Error(), "no open position") {
		t.Fatalf("expected PlaceProtectiveSl to fail closed when flat, got %v", err)
	}

	// (b) Live mock CLI mode: transient `swap algo orders` failure during a stop-loosening SyncPositionSl / PlaceProtectiveSl
	//     MUST fail closed without placing a wider SL or canceling existing tighter SL algos!
	tmp := t.TempDir()
	opsLogPath := filepath.Join(tmp, "transient_ops.log")
	modeFile := filepath.Join(tmp, "cli_mode.txt")
	mockBin := filepath.Join(tmp, "mock_okx_transient.sh")

	script := `#!/usr/bin/env python3
import json, os, sys

args = sys.argv[1:]
mode = open("` + modeFile + `").read().strip() if os.path.exists("` + modeFile + `") else "algo_list_err"

if args[2:4] == ["swap", "positions"]:
    if mode == "pos_err":
        sys.stderr.write("transient positions timeout\n")
        sys.exit(1)
    if mode == "flat":
        print(json.dumps([]))
    else:
        print(json.dumps([{"instId": "ETH-USDT-SWAP", "pos": "2.0", "posSide": "net", "markPx": "3200", "liqPx": "2580", "mgnMode": "isolated", "lever": "5"}]))
elif args[2:5] == ["swap", "algo", "orders"]:
    if mode == "algo_list_err":
        sys.stderr.write("transient swap algo orders timeout\n")
        sys.exit(1)
    print(json.dumps([{"algoId": "tight_sl_1", "instId": "ETH-USDT-SWAP", "side": "sell", "sz": "2.0", "slTriggerPx": "3150", "slTriggerPxType": "mark", "state": "live"}]))
elif args[2:5] in (["swap", "algo", "place"], ["swap", "algo", "cancel"], ["swap", "algo", "amend"]):
    with open("` + opsLogPath + `", "a") as lf:
        lf.write("WRITE_CALLED:" + " ".join(args[2:]) + "\n")
    print(json.dumps([{"algoId": "bad_write", "sCode": "0", "sMsg": ""}]))
else:
    print(json.dumps([]))
`
	if err := os.WriteFile(mockBin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	var cfg contracts.V9Config
	cfg.Autonomous.ExecutionMode = "live"
	cfg.Account.UID = "21"
	cfg.Paths.OkxCliBin = mockBin
	cfg.Paths.LegacyStateDir = filepath.Join(tmp, "state")
	cfg.Paths.StateDir = filepath.Join(tmp, "state", "v9")
	adp := NewAdapter(tmp, &cfg)

	// 1) Transient `swap algo orders` failure while attempting to loosen SL from 3150 -> 3050: MUST fail closed with 0 writes!
	_ = os.WriteFile(modeFile, []byte("algo_list_err"), 0o644)
	if _, err := adp.SyncPositionSl(ctx, "ETH-USDT-SWAP", "long", nil, 2.0, 3050.0); err == nil {
		t.Fatalf("expected SyncPositionSl to fail closed on swap algo orders error")
	}
	if _, err := adp.PlaceProtectiveSl(ctx, "ETH-USDT-SWAP", "long", 2.0, 3050.0); err == nil {
		t.Fatalf("expected PlaceProtectiveSl to fail closed on swap algo orders error")
	}

	// 2) Transient `swap positions` failure: MUST fail closed with 0 writes!
	_ = os.WriteFile(modeFile, []byte("pos_err"), 0o644)
	if _, err := adp.SyncPositionSl(ctx, "ETH-USDT-SWAP", "long", nil, 2.0, 3160.0); err == nil {
		t.Fatalf("expected SyncPositionSl to fail closed on swap positions error")
	}

	// 3) Flat exchange positions (`swap positions` returns `[]`): MUST fail closed with 0 writes!
	_ = os.WriteFile(modeFile, []byte("flat"), 0o644)
	if _, err := adp.SyncPositionSl(ctx, "ETH-USDT-SWAP", "long", nil, 2.0, 3160.0); err == nil || !strings.Contains(err.Error(), "no open position") {
		t.Fatalf("expected SyncPositionSl to fail closed on flat exchange positions, got %v", err)
	}
	if _, err := adp.PlaceProtectiveSl(ctx, "ETH-USDT-SWAP", "long", 2.0, 3160.0); err == nil || !strings.Contains(err.Error(), "no open position") {
		t.Fatalf("expected PlaceProtectiveSl to fail closed on flat exchange positions, got %v", err)
	}

	if raw, err := os.ReadFile(opsLogPath); err == nil && len(raw) > 0 {
		t.Fatalf("expected ZERO exchange writes across all fail-closed scenarios, got:\n%s", string(raw))
	}
}
