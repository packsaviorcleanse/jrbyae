package main

import (
	"context"
	"strings"
	"testing"

	"aether-v9/cmd/internal/gateway"
	"aether-v9/pkg/contracts"
	"aether-v9/pkg/kernelclient"
	"aether-v9/pkg/market"
)

func TestDaemonSyncNeedsNoPilotOrAccountAdapter(t *testing.T) {
	root := t.TempDir()
	var cfg contracts.V9Config
	cfg.Autonomous.ExecutionMode = "sim"
	cfg.Autonomous.AutoExecuteEntries = true
	d := daemonServer{cfg: &cfg, feed: market.NewFeed(root, &cfg), kc: kernelclient.NewClient(root, &cfg)}
	for _, cmd := range []string{"sync", gateway.MarketSyncRPC} {
		resp := d.dispatch(context.Background(), DaemonRPCRequest{Cmd: cmd})
		if !resp.Ok || resp.Executed || resp.Account != nil || resp.Scan != nil || len(resp.Positions) > 0 {
			t.Fatalf("unexpected %s response: %+v", cmd, resp)
		}
	}
}

func TestRejectStaleDaemonExecutionRequests(t *testing.T) {
	var cfg contracts.V9Config
	cfg.Autonomous.ExecutionMode = "live"
	cfg.Account.Profile = "isolated"
	cfg.Account.UID = "12345"
	d := daemonServer{cfg: &cfg}
	target := gateway.ExecutionTarget(&cfg)
	other := cfg
	other.Account.UID = "12346"
	for _, cmd := range []string{"open", "close", "sl"} {
		for _, req := range []DaemonRPCRequest{
			{Cmd: cmd, Execute: true, ExecutionTarget: target},
			{Cmd: "execute_" + cmd, Execute: true},
			{Cmd: "execute_" + cmd, Execute: true, ExecutionTarget: "sim"},
			{Cmd: "execute_" + cmd, Execute: true, ExecutionTarget: gateway.ExecutionTarget(&other)},
		} {
			resp := d.dispatch(context.Background(), req)
			if resp.Ok || resp.Executed || !strings.HasPrefix(resp.Error, "EXECUTION_TARGET_") || strings.Contains(resp.Error, cfg.Account.UID) {
				t.Fatalf("unexpected %s response: %+v", cmd, resp)
			}
		}
	}
	// A matching sim target passes the routing check, then fails ordinary
	// order validation because the test deliberately supplies no instrument.
	cfg.Autonomous.ExecutionMode = "sim"
	resp := d.dispatch(context.Background(), DaemonRPCRequest{Cmd: "execute_open", Execute: true, ExecutionTarget: gateway.ExecutionTarget(&cfg)})
	if !strings.Contains(resp.Error, "invalid open parameters") {
		t.Fatalf("simulation did not reach parameter validation: %+v", resp)
	}
}
