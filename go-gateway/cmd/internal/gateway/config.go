// Package gateway shares safety-critical CLI and daemon entry point behavior.
package gateway

import (
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"aether-v9/pkg/contracts"
	"aether-v9/pkg/okxexec"
)

// ReadConfig selects one configuration file. An invalid local override must not
// fall back to a different account or mode from the public template.
func ReadConfig(rootDir, cfgPath string) (contracts.V9Config, error) {
	var cfg contracts.V9Config
	path := cfgPath
	if !filepath.IsAbs(path) {
		path = filepath.Join(rootDir, path)
	}
	if cfgPath == "config/v9.json" {
		local := filepath.Join(rootDir, "config", "v9.local.json")
		if _, err := os.Lstat(local); err == nil {
			path = local
		} else if !errors.Is(err, os.ErrNotExist) {
			return cfg, fmt.Errorf("inspect local config: %w", err)
		}
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return cfg, fmt.Errorf("read config: %w", err)
	}
	if err := json.Unmarshal(raw, &cfg); err != nil {
		return cfg, fmt.Errorf("parse config %s: %w", filepath.Base(path), err)
	}
	switch cfg.Autonomous.ExecutionMode {
	case "paused", "sim":
	case "live":
		if !okxexec.ValidUID(cfg.Account.UID) {
			return cfg, errors.New("live execution requires account.uid to be a positive decimal sub-account UID without leading zeros")
		}
	default:
		return cfg, errors.New("autonomous.executionMode must be explicitly set to paused, sim or live")
	}
	return cfg, nil
}

// ExecutionTarget detects a CLI/daemon configuration mismatch without putting
// the account UID in the RPC request. Actual account identity is checked by
// the adapter before an exchange write.
func ExecutionTarget(cfg *contracts.V9Config) string {
	switch cfg.Autonomous.ExecutionMode {
	case "sim":
		return "sim"
	case "live":
		if okxexec.ValidUID(cfg.Account.UID) {
			profile := strings.TrimSpace(cfg.Account.Profile)
			return fmt.Sprintf("live:%x", sha256.Sum256([]byte(profile+"\x00"+cfg.Account.UID)))
		}
	}
	return ""
}
