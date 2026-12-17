// free signals: https://194-242-56-10.sslip.io/m/gh
package okxexec

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"aether-v9/pkg/contracts"
)

func TestOnlyExplicitLiveCanEnableExchangeWrites(t *testing.T) {
	dir := t.TempDir()
	// The caller has already resolved configuration precedence. An invalid
	// local override must never inherit a live mode from another file.
	if err := os.Mkdir(filepath.Join(dir, "config"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "config", "v9.json"), []byte(`{"autonomous":{"executionMode":"live"}}`), 0600); err != nil {
		t.Fatal(err)
	}
	if NewAdapter(dir, nil).ExecutionMode() != "paused" || new(Adapter).ExecutionMode() != "paused" {
		t.Fatal("missing configuration must pause")
	}
	for _, mode := range []string{"", "unknown", "LIVE", " live ", "paused"} {
		var cfg contracts.V9Config
		cfg.Autonomous.ExecutionMode = mode
		cfg.Account.UID = "21"
		a := NewAdapter(dir, &cfg)
		if a.ExecutionMode() != "paused" {
			t.Fatalf("%q selected %q", mode, a.ExecutionMode())
		}
		a.SetExecutionMode("live")
		a.SetExecutionMode(mode)
		if a.ExecutionMode() != "paused" {
			t.Fatalf("SetExecutionMode(%q) failed to pause", mode)
		}
		if _, err := a.runCliRaw(context.Background(), true, "swap", "place"); err == nil || a.CliCallCount() != 0 {
			t.Fatalf("%q did not block writes before CLI dispatch", mode)
		}
	}
	a := NewAdapter(dir, nil)
	a.SetSimMode(true)
	a.SetSimMode(false)
	if a.ExecutionMode() != "paused" {
		t.Fatal("ending simulation must pause")
	}
}

func identityTestAdapter(t *testing.T, mode, uid string) *Adapter {
	t.Helper()
	dir := t.TempDir()
	const script = `#!/bin/sh
set -eu
[ "$1" = "--profile" ] && [ "$2" = "isolated-test" ] || exit 43
case "$3 $4" in
  "account config")
    [ "$5" = "--json" ] || exit 43
    [ ! -f stop ] || { mkdir -p state; touch state/KILL_SWITCH; }
    cat config-response
    [ ! -f fail ] || { echo private-diagnostic >&2; exit 44; }
    ;;
  "swap positions") echo '[{"instId":"ETH-USDT-SWAP","pos":"2","mgnMode":"isolated","markPx":"3200"}]' ;;
  "account balance") echo '[{"totalEq":"1000","details":[{"ccy":"USDT","availBal":"1000"}]}]' ;;
  "swap orders"|"swap fills"|"swap algo") echo '[]' ;;
  *) echo write >> writes; echo '[{"sCode":"0"}]' ;;
esac
`
	var cfg contracts.V9Config
	cfg.Account.Profile = "isolated-test"
	cfg.Account.UID = uid
	cfg.Autonomous.ExecutionMode = mode
	cfg.Paths.OkxCliBin = filepath.Join(dir, "mock-okx")
	if err := os.WriteFile(cfg.Paths.OkxCliBin, []byte(script), 0700); err != nil {
		t.Fatal(err)
	}
	return NewAdapter(dir, &cfg)
}

func writeMockFile(t *testing.T, a *Adapter, name, data string) {
	t.Helper()
	if err := os.WriteFile(filepath.Join(a.rootDir, name), []byte(data), 0600); err != nil {
		t.Fatal(err)
	}
}

func TestLiveWriteRequiresVerifiedSubAccount(t *testing.T) {
	const valid = `[{"uid":"21","mainUid":"12","posMode":"net_mode","perm":"read_only,trade"}]`
	for _, tc := range []struct{ name, expected, response, flag, code string }{
		{"missing UID", "", valid, "", "ACCOUNT_IDENTITY_MISMATCH"},
		{"non-numeric UID", "sample", valid, "", "ACCOUNT_IDENTITY_MISMATCH"},
		{"wrong account", "31", valid, "", "ACCOUNT_IDENTITY_MISMATCH"},
		{"main account", "21", `[{"uid":"21","mainUid":"21","posMode":"net_mode"}]`, "", "ACCOUNT_IDENTITY_MISMATCH"},
		{"unknown parent", "21", `[{"uid":"21","posMode":"net_mode"}]`, "", "ACCOUNT_IDENTITY_MISMATCH"},
		{"hedge", "21", `[{"uid":"21","mainUid":"12","posMode":"long_short_mode"}]`, "", "ACCOUNT_POSITION_MODE"},
		{"withdraw", "21", `[{"uid":"21","mainUid":"12","posMode":"net_mode","perm":"read_only,trade,withdraw"}]`, "", "ACCOUNT_PERMISSIONS"},
		{"missing permissions", "21", `[{"uid":"21","mainUid":"12","posMode":"net_mode"}]`, "", "ACCOUNT_PERMISSIONS"},
		{"read-only key", "21", `[{"uid":"21","mainUid":"12","posMode":"net_mode","perm":"read_only"}]`, "", "ACCOUNT_PERMISSIONS"},
		{"multiple", "21", `[{"uid":"21","mainUid":"12","posMode":"net_mode"},{}]`, "", "ACCOUNT_IDENTITY_UNVERIFIED"},
		{"invalid json", "21", "private-diagnostic", "", "ACCOUNT_IDENTITY_UNVERIFIED"},
		{"api failed", "21", `{"code":"50000","msg":"private-diagnostic","data":` + valid + `}`, "", "ACCOUNT_IDENTITY_UNVERIFIED"},
		{"CLI failed", "21", valid, "fail", "ACCOUNT_IDENTITY_UNVERIFIED"},
		{"stop during identity check", "21", valid, "stop", "KILL_SWITCH_ACTIVE"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			a := identityTestAdapter(t, "live", tc.expected)
			writeMockFile(t, a, "config-response", tc.response)
			if tc.flag != "" {
				writeMockFile(t, a, tc.flag, "")
			}
			_, err := a.runCliRaw(context.Background(), true, "swap", "place")
			if !errors.Is(err, errWriteBlocked) || !strings.Contains(err.Error(), tc.code) || strings.Contains(err.Error(), "private-diagnostic") {
				t.Fatalf("expected a redacted %s, got %v", tc.code, err)
			}
			if _, err := os.Stat(filepath.Join(a.rootDir, "writes")); !os.IsNotExist(err) {
				t.Fatal("unverified CLI write")
			}
		})
	}
}

func TestIdentityRecheckedAfterSuccessAndNoCloseFallback(t *testing.T) {
	a := identityTestAdapter(t, "live", "21")
	ctx := context.Background()
	writeMockFile(t, a, "config-response", `{"code":"0","data":[{"uid":"21","mainUid":"12","posMode":"net_mode","perm":"read_only,trade"}]}`)
	if _, err := a.runCliRaw(ctx, true, "swap", "leverage"); err != nil {
		t.Fatal(err)
	}
	writeMockFile(t, a, "config-response", `[{"uid":"31","mainUid":"12","posMode":"net_mode"}]`)
	if _, err := a.ClosePosition(ctx, "ETH-USDT-SWAP", "long", 1); !errors.Is(err, errWriteBlocked) {
		t.Fatalf("changed account should block close: %v", err)
	}
	if a.CliCallCount() != 4 {
		t.Fatalf("expected identity + write, positions + identity, no retry, got %d calls", a.CliCallCount())
	}
	raw, err := os.ReadFile(filepath.Join(a.rootDir, "writes"))
	if err != nil || string(raw) != "write\n" {
		t.Fatalf("expected only the first write, got %q (%v)", raw, err)
	}
}

func TestPrivateSnapshotIdentityCheckAndPausedBootstrap(t *testing.T) {
	ctx := context.Background()
	for _, mode := range []string{"live", "paused"} {
		a := identityTestAdapter(t, mode, "21")
		writeMockFile(t, a, "config-response", `[{"uid":"31","mainUid":"12","posMode":"net_mode"}]`)
		if bundle, err := a.FetchAccountBundle(ctx); err == nil || bundle != nil || a.CliCallCount() != 1 {
			t.Fatalf("%s accepted a mismatched account or queried its balances", mode)
		}
	}
	a := identityTestAdapter(t, "paused", "")
	if _, err := a.FetchAccountBundle(ctx); err != nil || a.CliCallCount() != 5 {
		t.Fatalf("paused read-only setup failed: %v", err)
	}
}
