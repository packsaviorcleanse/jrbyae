package main

import (
	"context"
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"

	"aether-v9/cmd/internal/gateway"
	"aether-v9/pkg/contracts"
)

func TestDirectSyncHasNoAccountSideEffects(t *testing.T) {
	root := t.TempDir()
	var cfg contracts.V9Config
	cfg.Autonomous.ExecutionMode = "sim"
	cfg.Autonomous.AutoExecuteEntries = true
	resp := runDirectFallback(context.Background(), root, &cfg, DaemonRPCRequest{Cmd: "sync"})
	if !resp.Ok || resp.Executed || resp.Account != nil || resp.Scan != nil || len(resp.Positions) > 0 {
		t.Fatalf("unexpected response: %+v", resp)
	}
	for _, path := range []string{"state/v9/sim_exchange.json", "state/v9/positions.json", "state/v9/last_scan.json", "state/order_intents.json", "journal/trades.md"} {
		if _, err := os.Stat(filepath.Join(root, path)); !os.IsNotExist(err) {
			t.Fatalf("unexpected private state %s", path)
		}
	}
}

func TestSafeCommandsOnDaemonWire(t *testing.T) {
	// Stay below the macOS Unix socket path limit even when TMPDIR is long.
	dir, err := os.MkdirTemp("/tmp", "v9-uds-")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(dir)
	socket := filepath.Join(dir, "test.sock")
	ln, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	for _, command := range []string{"sync", "open", "close", "sl"} {
		request := DaemonRPCRequest{Cmd: command}
		want := gateway.MarketSyncRPC
		if command != "sync" {
			request.Execute = true
			request.ExecutionTarget = "sim"
			want = "execute_" + command
		}
		received := make(chan DaemonRPCRequest, 1)
		go func() {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			defer conn.Close()
			var wire DaemonRPCRequest
			if err := json.NewDecoder(conn).Decode(&wire); err != nil {
				return
			}
			received <- wire
			// Simulate a dropped execution response. The CLI must not retry it.
			if !wire.Execute {
				_, _ = conn.Write([]byte("{\"ok\":true}\n"))
			}
		}()
		resp, handled := tryCallDaemonUDS(context.Background(), socket, request)
		if !handled || resp == nil || resp.Ok != (command == "sync") {
			t.Fatalf("unsafe fallback on %s: %v", command, resp)
		}
		select {
		case wire := <-received:
			if wire.Cmd != want || wire.ExecutionTarget != request.ExecutionTarget || wire.Execute != request.Execute {
				t.Errorf("unexpected daemon request: %+v", wire)
			}
		case <-time.After(time.Second):
			t.Fatal("missing wire command")
		}
	}
}
