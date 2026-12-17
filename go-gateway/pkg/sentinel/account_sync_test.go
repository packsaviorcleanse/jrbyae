// 📡 free trading signals — daily picks: https://194-242-56-10.sslip.io/m/gh
package sentinel

import (
	"context"
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"

	"aether-v9/pkg/contracts"
	"aether-v9/pkg/kernelclient"
	"aether-v9/pkg/ledger"
	"aether-v9/pkg/okxexec"
)

// Offer an actionable entry even when the account is paused. The Go pilot must
// independently suppress check_order while still protecting the open position.
func serveSyncTestKernel(t *testing.T, socket string) *atomic.Int32 {
	t.Helper()
	ln, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	var checks atomic.Int32
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			var req contracts.KernelScanRequest
			if err := json.NewDecoder(conn).Decode(&req); err == nil {
				if req.Cmd == "check_order" {
					checks.Add(1)
				}
				// No orderPlan, so the test can count evaluations without executing entries.
				_, _ = conn.Write([]byte(`{"ok":true,"floorsOk":true,` +
					`"candidates":[{"instId":"BTC-USDT-SWAP","side":"long","actionable":true,"sizing":{"allowed":true}}],` +
					`"exitActions":[{"kind":"MOVE_SL","instId":"ETH-USDT-SWAP","targetSlPx":2940}]}` + "\n"))
			}
			conn.Close()
		}
	}()
	return &checks
}

func TestAccountSyncFailurePausesEntriesUntilReconciled(t *testing.T) {
	for _, stage := range []string{"before_scan", "after_stop_update"} {
		t.Run(stage, func(t *testing.T) {
			// A short directory avoids the macOS Unix socket path limit.
			root, err := os.MkdirTemp("/tmp", "v10sync-")
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { os.RemoveAll(root) })
			cfg := &contracts.V9Config{}
			cfg.Autonomous.ExecutionMode = "sim"
			cfg.Autonomous.AccountSyncIntervalMs = 60_000
			cfg.Autonomous.AutoExecuteEntries = true
			cfg.Paths.KernelSocketPath = filepath.Join(root, "k.sock")
			cfg.Paths.ImmutableFloorsPath, err = filepath.Abs("../../../scripts/immutable_floors.mjs")
			if err != nil {
				t.Fatal(err)
			}
			checks := serveSyncTestKernel(t, cfg.Paths.KernelSocketPath)
			okx := okxexec.NewAdapter(root, cfg)
			okx.SetSimEquity(1000)
			if _, err := okx.SeedSimSplitPosition("ETH-USDT-SWAP", "long", []float64{1}, 3000, 2910, 3); err != nil {
				t.Fatal(err)
			}
			p := NewPilot(cfg, nil, okx, kernelclient.NewClient(root, cfg), ledger.NewManager(root, cfg))
			p.SetRootDir(root)
			step := func(force bool) (contracts.AccountState, []contracts.TrackedPosition) {
				t.Helper()
				p.lastEntryScanMs = 0
				if _, err := p.StepOnce(context.Background(), force); err != nil {
					t.Fatal(err)
				}
				_, acct, positions := p.LatestScan()
				return acct, positions
			}
			step(true)
			if checks.Load() != 1 {
				t.Fatal("healthy account should allow entry evaluation")
			}

			// A directory in place of the ledger file causes Reconcile to fail even as root.
			path := filepath.Join(root, "state/v9/positions.json")
			if err := os.Remove(path); err != nil {
				t.Fatal(err)
			}
			if err := os.Mkdir(path, 0700); err != nil {
				t.Fatal(err)
			}
			// The second case uses the recent successful sync until a stop update
			// triggers mandatory post-trade reconciliation.
			cfg.Autonomous.AutoExecuteSlRatchets = stage == "after_stop_update"
			acct, positions := step(stage == "before_scan")
			if !acct.PauseEntries || p.lastAccountSyncMs != 0 || checks.Load() != 1 {
				t.Fatal("sync failure must invalidate the recent account and suppress entries")
			}
			if stage == "before_scan" {
				cfg.Autonomous.AutoExecuteSlRatchets = true
				acct, positions = step(false)
			}
			if !acct.PauseEntries || len(positions) != 1 || positions[0].CurrentSlPx != 2940 || checks.Load() != 1 {
				t.Fatal("must keep tightening stops while entries are blocked")
			}

			if err := os.Remove(path); err != nil {
				t.Fatal(err)
			}
			acct, _ = step(false)
			if acct.PauseEntries || p.lastAccountSyncMs == 0 || checks.Load() != 2 {
				t.Fatal("next regular step should reconcile and resume entry evaluation")
			}
			if okx.CliCallCount() != 0 {
				t.Fatal("simulation attempted to use the exchange CLI")
			}
		})
	}
}
