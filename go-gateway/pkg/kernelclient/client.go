// free signals: https://194-242-56-10.sslip.io/m/gh
package kernelclient

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"aether-v9/pkg/contracts"
)

const (
	udsDefaultTimeout = 2 * time.Second
	udsPingTimeout    = 350 * time.Millisecond
	serverReadyWait   = 1500 * time.Millisecond
	cliScanTimeout    = 5 * time.Second
	cliEvolveTimeout  = 30 * time.Second
)

type EvolveOptions struct {
	Days        int
	Challengers int
	Promote     bool
	Mode        string // "rolling_4h" | "daily_full" | "regime_shift"
	CutoffTsMs  int64
}

type Client struct {
	rootDir          string
	barsDir          string
	stateDir         string
	floorsPath       string
	socketPath       string
	evolveReportPath string

	procMu      sync.Mutex
	serverCmd   *exec.Cmd
	supervising atomic.Bool
	closed      atomic.Bool
}

func NewClient(rootDir string, cfg *contracts.V9Config) *Client {
	if rootDir == "" {
		rootDir, _ = os.Getwd()
	}
	rootDir, _ = filepath.Abs(rootDir)

	barsRel := filepath.Join("data", "v9", "bars")
	stateRel := filepath.Join("state", "v9")
	floorsRel := filepath.Join("scripts", "immutable_floors.mjs")
	sockRel := filepath.Join("state", "v9", "kernel.sock")
	evolveRel := filepath.Join("state", "v9", "evolution_latest.json")

	if cfg != nil {
		if strings.TrimSpace(cfg.Paths.BarsDir) != "" {
			barsRel = strings.TrimSpace(cfg.Paths.BarsDir)
		}
		if strings.TrimSpace(cfg.Paths.StateDir) != "" {
			stateRel = strings.TrimSpace(cfg.Paths.StateDir)
		}
		if strings.TrimSpace(cfg.Paths.ImmutableFloorsPath) != "" {
			floorsRel = strings.TrimSpace(cfg.Paths.ImmutableFloorsPath)
		}
		if strings.TrimSpace(cfg.Paths.KernelSocketPath) != "" {
			sockRel = strings.TrimSpace(cfg.Paths.KernelSocketPath)
		}
		if strings.TrimSpace(cfg.Paths.EvolutionReportPath) != "" {
			evolveRel = strings.TrimSpace(cfg.Paths.EvolutionReportPath)
		}
	}

	resolve := func(p string) string {
		if filepath.IsAbs(p) {
			return p
		}
		return filepath.Join(rootDir, p)
	}

	return &Client{
		rootDir:          rootDir,
		barsDir:          resolve(barsRel),
		stateDir:         resolve(stateRel),
		floorsPath:       resolve(floorsRel),
		socketPath:       resolve(sockRel),
		evolveReportPath: resolve(evolveRel),
	}
}

func (c *Client) resolveKernelBin() (string, error) {
	candidates := []string{
		filepath.Join(c.rootDir, "bin", "v9-kernel"),
		filepath.Join(c.rootDir, "rust-core", "target", "release", "v9-kernel"),
	}
	for _, p := range candidates {
		if st, err := os.Stat(p); err == nil && !st.IsDir() {
			return p, nil
		}
	}
	return "", fmt.Errorf("v9-kernel binary not found at %s", candidates[0])
}

func (c *Client) buildServeArgs() []string {
	args := []string{
		"serve",
		"--bars-dir", c.barsDir,
		"--state-dir", c.stateDir,
		"--socket", c.socketPath,
	}
	if _, err := os.Stat(c.floorsPath); err == nil {
		args = append(args, "--floors-path", c.floorsPath)
	}
	return args
}

// EnsureKernelServer checks if state/v9/kernel.sock responds to {"cmd":"ping"};
// if not and bin/v9-kernel exists, spawns `bin/v9-kernel serve --bars-dir ... --state-dir ... --socket ...`
// as a supervised background child process and waits up to 1.5s for socket readiness.
func (c *Client) EnsureKernelServer(ctx context.Context) error {
	if c.pingSocket(ctx, udsPingTimeout) == nil {
		return nil
	}

	c.procMu.Lock()
	defer c.procMu.Unlock()

	if c.pingSocket(ctx, udsPingTimeout) == nil {
		return nil
	}

	binPath, err := c.resolveKernelBin()
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(c.socketPath), 0o755); err != nil {
		return fmt.Errorf("EnsureKernelServer mkdir %s: %w", filepath.Dir(c.socketPath), err)
	}
	_ = os.MkdirAll(c.stateDir, 0o755)

	if err := c.spawnServerLocked(binPath); err != nil {
		return err
	}

	deadline := time.Now().Add(serverReadyWait)
	for time.Now().Before(deadline) {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if c.pingSocket(ctx, 200*time.Millisecond) == nil {
			return nil
		}
		time.Sleep(25 * time.Millisecond)
	}
	return fmt.Errorf("v9-kernel UDS %s did not become ready within %s", c.socketPath, serverReadyWait)
}

func (c *Client) Close() error {
	c.closed.Store(true)
	c.procMu.Lock()
	defer c.procMu.Unlock()
	if c.serverCmd != nil && c.serverCmd.Process != nil {
		_ = c.serverCmd.Process.Kill()
		c.serverCmd = nil
	}
	return nil
}

func (c *Client) spawnServerLocked(binPath string) error {
	if c.serverCmd != nil && c.serverCmd.Process != nil {
		_ = c.serverCmd.Process.Kill()
		c.serverCmd = nil
	}

	cmd := exec.Command(binPath, c.buildServeArgs()...)
	cmd.Dir = c.rootDir
	cmd.Stdout = io.Discard
	cmd.Stderr = io.Discard
	if err := cmd.Start(); err != nil {
		return fmt.Errorf("spawn v9-kernel serve: %w", err)
	}
	c.serverCmd = cmd

	if c.supervising.CompareAndSwap(false, true) {
		go c.superviseLoop(cmd)
	} else {
		go func(child *exec.Cmd) { _ = child.Wait() }(cmd)
	}
	return nil
}

func (c *Client) superviseLoop(initial *exec.Cmd) {
	defer c.supervising.Store(false)
	cur := initial
	backoff := 150 * time.Millisecond

	for {
		if cur != nil {
			_ = cur.Wait()
		}
		if c.closed.Load() {
			return
		}
		time.Sleep(backoff)
		if c.closed.Load() {
			return
		}
		if c.pingSocket(context.Background(), udsPingTimeout) == nil {
			return
		}
		binPath, err := c.resolveKernelBin()
		if err != nil {
			return
		}
		c.procMu.Lock()
		if c.closed.Load() {
			c.procMu.Unlock()
			return
		}
		cmd := exec.Command(binPath, c.buildServeArgs()...)
		cmd.Dir = c.rootDir
		cmd.Stdout = io.Discard
		cmd.Stderr = io.Discard
		if startErr := cmd.Start(); startErr != nil {
			c.procMu.Unlock()
			if backoff < 2*time.Second {
				backoff *= 2
			}
			cur = nil
			continue
		}
		c.serverCmd = cmd
		cur = cmd
		backoff = 150 * time.Millisecond
		c.procMu.Unlock()
	}
}

func (c *Client) pingSocket(ctx context.Context, timeout time.Duration) error {
	req := contracts.KernelScanRequest{
		Cmd:   "ping",
		NowMs: time.Now().UnixMilli(),
	}
	raw, err := c.callUDSRaw(ctx, timeout, req)
	if err != nil {
		return err
	}
	var resp struct {
		Ok    bool   `json:"ok"`
		Error string `json:"error"`
	}
	if err := json.Unmarshal(raw, &resp); err != nil {
		return err
	}
	if !resp.Ok && resp.Error != "" {
		return errors.New(resp.Error)
	}
	return nil
}

func (c *Client) callUDSRaw(ctx context.Context, timeout time.Duration, req any) ([]byte, error) {
	if timeout <= 0 {
		timeout = udsDefaultTimeout
	}
	callCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	payload, err := json.Marshal(req)
	if err != nil {
		return nil, fmt.Errorf("marshal kernel request: %w", err)
	}
	payload = append(payload, '\n')

	var d net.Dialer
	conn, err := d.DialContext(callCtx, "unix", c.socketPath)
	if err != nil {
		return nil, err
	}
	defer conn.Close()

	if dl, ok := callCtx.Deadline(); ok {
		_ = conn.SetDeadline(dl)
	}

	if _, err := conn.Write(payload); err != nil {
		return nil, fmt.Errorf("write kernel.sock: %w", err)
	}

	reader := bufio.NewReaderSize(conn, 128*1024)
	line, err := reader.ReadBytes('\n')
	line = bytes.TrimSpace(line)
	if err != nil && (!errors.Is(err, io.EOF) || len(line) == 0) {
		return nil, fmt.Errorf("read kernel.sock: %w", err)
	}
	if len(line) == 0 {
		return nil, errors.New("empty response from kernel.sock")
	}
	return line, nil
}

func (c *Client) callKernelScanOrCheck(ctx context.Context, cmdName string, req contracts.KernelScanRequest) (*contracts.KernelScanResponse, error) {
	req.Cmd = cmdName
	if req.NowMs <= 0 {
		req.NowMs = time.Now().UnixMilli()
	}

	raw, err := c.callUDSRaw(ctx, udsDefaultTimeout, req)
	if err != nil {
		if ensureErr := c.EnsureKernelServer(ctx); ensureErr == nil {
			raw, err = c.callUDSRaw(ctx, udsDefaultTimeout, req)
		}
	}
	if err == nil {
		return decodeScanResponse(raw)
	}

	return c.runCliFallback(ctx, cmdName, req)
}

func (c *Client) runCliFallback(ctx context.Context, cmdName string, req contracts.KernelScanRequest) (*contracts.KernelScanResponse, error) {
	binPath, err := c.resolveKernelBin()
	if err != nil {
		return nil, fmt.Errorf("kernel UDS unavailable and CLI binary missing: %w", err)
	}

	tmpDir := filepath.Dir(c.socketPath)
	if mkErr := os.MkdirAll(tmpDir, 0o755); mkErr != nil {
		tmpDir = os.TempDir()
	}
	tmpFile, err := os.CreateTemp(tmpDir, ".kernel_req_*.json")
	if err != nil {
		return nil, fmt.Errorf("create temp kernel req: %w", err)
	}
	tmpPath := tmpFile.Name()
	defer os.Remove(tmpPath)

	enc, err := json.Marshal(req)
	if err != nil {
		tmpFile.Close()
		return nil, err
	}
	if _, err := tmpFile.Write(enc); err != nil {
		tmpFile.Close()
		return nil, err
	}
	_ = tmpFile.Close()

	var cliArgs []string
	switch cmdName {
	case "check_order":
		cliArgs = []string{"check-order", "--bars-dir", c.barsDir, "--state-dir", c.stateDir, "--req-file", tmpPath}
	default:
		cliArgs = []string{"scan", "--bars-dir", c.barsDir, "--state-dir", c.stateDir, "--req-file", tmpPath, "--json"}
	}
	if _, fErr := os.Stat(c.floorsPath); fErr == nil {
		cliArgs = append(cliArgs, "--floors-path", c.floorsPath)
	}

	callCtx, cancel := context.WithTimeout(ctx, cliScanTimeout)
	defer cancel()

	cmd := exec.CommandContext(callCtx, binPath, cliArgs...)
	cmd.Dir = c.rootDir
	cmd.WaitDelay = 500 * time.Millisecond

	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr

	if runErr := cmd.Run(); runErr != nil {
		if jsonBytes, ok := findJSONBytes(stdout.Bytes()); ok {
			if resp, decErr := decodeScanResponse(jsonBytes); decErr == nil {
				return resp, nil
			}
		}
		return nil, fmt.Errorf("v9-kernel %s CLI failed: %w (%s)", cmdName, runErr, strings.TrimSpace(stderr.String()))
	}

	jsonBytes, ok := findJSONBytes(stdout.Bytes())
	if !ok {
		return nil, fmt.Errorf("v9-kernel %s CLI returned non-JSON output", cmdName)
	}
	return decodeScanResponse(jsonBytes)
}

func decodeScanResponse(raw []byte) (*contracts.KernelScanResponse, error) {
	var resp contracts.KernelScanResponse
	if err := json.Unmarshal(raw, &resp); err != nil {
		return nil, fmt.Errorf("unmarshal KernelScanResponse: %w", err)
	}
	if !resp.Ok && resp.Error != "" {
		return &resp, fmt.Errorf("v9-kernel error: %s", resp.Error)
	}
	return &resp, nil
}

func (c *Client) Scan(ctx context.Context, req contracts.KernelScanRequest) (*contracts.KernelScanResponse, error) {
	return c.callKernelScanOrCheck(ctx, "scan", req)
}

func (c *Client) CheckOrder(ctx context.Context, req contracts.KernelScanRequest) (*contracts.KernelScanResponse, error) {
	return c.callKernelScanOrCheck(ctx, "check_order", req)
}

func (c *Client) ReloadBars(ctx context.Context) error {
	req := contracts.KernelScanRequest{
		Cmd:   "reload",
		NowMs: time.Now().UnixMilli(),
	}
	raw, err := c.callUDSRaw(ctx, udsDefaultTimeout, req)
	if err != nil {
		if ensureErr := c.EnsureKernelServer(ctx); ensureErr != nil {
			return nil
		}
		return nil
	}
	var resp struct {
		Ok    bool   `json:"ok"`
		Error string `json:"error"`
	}
	if err := json.Unmarshal(raw, &resp); err != nil {
		return err
	}
	if !resp.Ok && resp.Error != "" {
		return fmt.Errorf("v9-kernel reload failed: %s", resp.Error)
	}
	return nil
}

func (c *Client) RecordOutcome(ctx context.Context, alphaName string, side string, realizedR float64) error {
	return c.RecordOutcomeWithAccount(ctx, contracts.AccountState{}, -1, alphaName, side, realizedR)
}

func (c *Client) RecordOutcomeWithAccount(
	ctx context.Context,
	acct contracts.AccountState,
	alphaIdx int,
	alphaName string,
	side string,
	realizedR float64,
) error {
	outcome := map[string]any{
		"alpha":       alphaName,
		"side":        side,
		"sideIsShort": strings.EqualFold(side, "short"),
		"realizedR":   realizedR,
	}
	if alphaIdx >= 0 {
		outcome["alphaIdx"] = alphaIdx
	}
	payload := map[string]any{
		"cmd":     "record_outcome",
		"nowMs":   time.Now().UnixMilli(),
		"account": acct,
		"outcome": outcome,
	}
	_, err := c.callUDSRaw(ctx, udsDefaultTimeout, payload)
	return err
}

func (c *Client) RunEvolve(ctx context.Context, days int, challengers int, promote bool) (map[string]any, error) {
	return c.RunEvolveWithOpts(ctx, EvolveOptions{
		Days:        days,
		Challengers: challengers,
		Promote:     promote,
	})
}

func (c *Client) RunEvolveWithOpts(ctx context.Context, opts EvolveOptions) (map[string]any, error) {
	days := opts.Days
	if days <= 0 {
		days = 180
	}
	challengers := opts.Challengers
	if challengers <= 0 {
		challengers = 64
	}
	nowMs := time.Now().UnixMilli()
	if opts.CutoffTsMs > 0 {
		nowMs = opts.CutoffTsMs
	}

	// Fast path: if warm UDS server is listening, send evolve RPC over UDS so memory & disk update atomically.
	if c.pingSocket(ctx, udsPingTimeout) == nil {
		req := contracts.KernelScanRequest{
			Cmd:         "evolve",
			NowMs:       nowMs,
			CutoffTsMs:  opts.CutoffTsMs,
			Mode:        opts.Mode,
			Promote:     opts.Promote,
			Days:        days,
			Challengers: challengers,
		}
		if raw, err := c.callUDSRaw(ctx, cliEvolveTimeout, req); err == nil {
			var out map[string]any
			if jErr := json.Unmarshal(raw, &out); jErr == nil {
				return out, nil
			}
		}
	}

	// CLI path (`v9-kernel evolve`) when UDS is not active.
	if binPath, err := c.resolveKernelBin(); err == nil {
		_ = os.MkdirAll(filepath.Dir(c.evolveReportPath), 0o755)
		args := []string{
			"evolve",
			"--bars-dir", c.barsDir,
			"--state-dir", c.stateDir,
			"--days", strconv.Itoa(days),
			"--challengers", strconv.Itoa(challengers),
			"--out", c.evolveReportPath,
		}
		if strings.TrimSpace(opts.Mode) != "" {
			args = append(args, "--mode", strings.TrimSpace(opts.Mode))
		}
		if opts.CutoffTsMs > 0 {
			args = append(args, "--cutoff-ts-ms", strconv.FormatInt(opts.CutoffTsMs, 10))
		}
		if opts.Promote {
			args = append(args, "--promote")
		}
		if _, fErr := os.Stat(c.floorsPath); fErr == nil {
			args = append(args, "--floors-path", c.floorsPath)
		}

		callCtx, cancel := context.WithTimeout(ctx, cliEvolveTimeout)
		defer cancel()

		cmd := exec.CommandContext(callCtx, binPath, args...)
		cmd.Dir = c.rootDir
		cmd.WaitDelay = 500 * time.Millisecond

		var stdout, stderr bytes.Buffer
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr

		runErr := cmd.Run()
		if runErr == nil {
			if opts.Promote {
				_ = c.ReloadBars(ctx)
			}
			if jsonBytes, ok := findJSONBytes(stdout.Bytes()); ok {
				var out map[string]any
				if err := json.Unmarshal(jsonBytes, &out); err == nil {
					return out, nil
				}
			}
			if fileBytes, readErr := os.ReadFile(c.evolveReportPath); readErr == nil {
				var out map[string]any
				if err := json.Unmarshal(fileBytes, &out); err == nil {
					return out, nil
				}
			}
			return map[string]any{"ok": true, "output": strings.TrimSpace(stdout.String())}, nil
		}
		return nil, fmt.Errorf("v9-kernel evolve failed: %w (%s)", runErr, strings.TrimSpace(stderr.String()))
	}

	return nil, errors.New("v9-kernel binary not available for evolve")
}

func findJSONBytes(raw []byte) ([]byte, bool) {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 {
		return nil, false
	}
	if (trimmed[0] == '{' || trimmed[0] == '[') && json.Valid(trimmed) {
		return trimmed, true
	}
	for i := 0; i < len(trimmed); i++ {
		if trimmed[i] == '{' || trimmed[i] == '[' {
			if json.Valid(trimmed[i:]) {
				return trimmed[i:], true
			}
		}
	}
	return nil, false
}
