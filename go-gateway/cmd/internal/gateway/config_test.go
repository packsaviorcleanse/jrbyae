// free signals: https://194-242-56-10.sslip.io/m/gh
package gateway

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"aether-v9/pkg/contracts"
)

func TestReadConfigRequiresExplicitModeAndLiveUID(t *testing.T) {
	root := t.TempDir()
	for _, tc := range []struct {
		mode, uid string
		allowed   bool
	}{
		{"paused", "", true}, {"sim", "", true}, {"live", "123456", true},
		{"", "", false}, {"LIVE", "123", false}, {" live ", "123", false},
		{"typo", "123", false}, {"live", "", false}, {"live", "0", false},
		{"live", "0123", false}, {"live", "123bad", false}, {"live", "１２", false},
	} {
		body := fmt.Sprintf(`{"autonomous":{"executionMode":%q},"account":{"uid":%q}}`, tc.mode, tc.uid)
		if err := os.WriteFile(filepath.Join(root, "cfg.json"), []byte(body), 0600); err != nil {
			t.Fatal(err)
		}
		_, err := ReadConfig(root, "cfg.json")
		if (err == nil) != tc.allowed {
			t.Fatalf("mode=%q uid=%q: %v", tc.mode, tc.uid, err)
		}
	}
}

func TestInvalidLocalConfigCannotFallBackToLive(t *testing.T) {
	root := t.TempDir()
	dir := filepath.Join(root, "config")
	if err := os.Mkdir(dir, 0700); err != nil {
		t.Fatal(err)
	}
	base := `{"autonomous":{"executionMode":"live"},"account":{"uid":"123"}}`
	if err := os.WriteFile(filepath.Join(dir, "v9.json"), []byte(base), 0600); err != nil {
		t.Fatal(err)
	}
	for _, local := range []string{`{}`, `{"autonomous":{"executionMode":"dry"}}`, `not JSON`} {
		if err := os.WriteFile(filepath.Join(dir, "v9.local.json"), []byte(local), 0600); err != nil {
			t.Fatal(err)
		}
		if _, err := ReadConfig(root, "config/v9.json"); err == nil {
			t.Fatal("invalid local override accepted")
		}
	}
}

func TestExecutionTargetBindsLiveProfileAndUID(t *testing.T) {
	var cfg contracts.V9Config
	cfg.Autonomous.ExecutionMode = "live"
	cfg.Account.Profile = "test-subaccount"
	cfg.Account.UID = "123456789"
	target := ExecutionTarget(&cfg)
	if target == "" || strings.Contains(target, cfg.Account.UID) || strings.Contains(target, cfg.Account.Profile) {
		t.Fatal("expected an opaque account identifier")
	}
	cfg.Account.Profile = "another"
	if target == ExecutionTarget(&cfg) {
		t.Fatal("changed profile accepted")
	}
	cfg.Account.Profile = "test-subaccount"
	cfg.Account.UID = "123456780"
	if target == ExecutionTarget(&cfg) {
		t.Fatal("changed UID accepted")
	}
	cfg.Autonomous.ExecutionMode = "sim"
	if target == ExecutionTarget(&cfg) {
		t.Fatal("changed mode accepted")
	}
	cfg.Autonomous.ExecutionMode = "paused"
	if ExecutionTarget(&cfg) != "" {
		t.Fatal("paused must not have a writable target")
	}
}
