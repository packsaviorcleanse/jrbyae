# Project Operating Manual — AETHER-V10 Multi-Asset Autonomous Trading

This workspace runs **AETHER-V10**, a cross-market autonomous self-evolving perpetual trading system (Rust zero-dependency signal/risk/WFO kernel + Go autonomous gateway/1s sentinel + 3-theme minimalist dashboard) operating strictly inside a physically isolated OKX sub-account configured in `config/v9.local.json` (or `config/v9.json`).

## Cold-Start Boot Sequence (Mandatory for Any Fresh Session)
1. Read [README.md](README.md), [docs/SETUP_AND_OKX_KEY_GUIDE.md](docs/SETUP_AND_OKX_KEY_GUIDE.md), and [PLAYBOOK_V10.md](PLAYBOOK_V10.md) for the live AETHER-V10 architecture, dual-layer risk rules, and current starting genome ([state/v9/active_genome.json](state/v9/active_genome.json)).
2. Verify `node scripts/immutable_floors.mjs` (`ok: true`, SHA-256 `e7744772c24784a921ab49237e60b680d59111d4db9eda4d8a6ed1709f9f16af`) and inspect `config/v9.local.json` (falling back to [config/v9.json](config/v9.json), `autonomous.executionMode`: `"paused"` | `"sim"` | `"live"`).
3. Never read or echo `~/.okx/config.toml` secrets, never pass `--no-log`, never install `okx` globally — always invoke `./node_modules/.bin/okx` via `npm run okx -- <read-only-query>`, `./bin/v9`, or `okx-trade-kit_okx-trade` MCP.
4. Prefix Node/Go exchange calls with `NODE_USE_ENV_PROXY=1` when using environment HTTP(S) proxies, and build native binaries via `npm run build` (`node scripts/build.mjs`).
5. Obey `.agents/plugins/okx-trade-kit/rules/AGENTS.md` and the personal-use terms in `LICENSE`. Repository access never authorizes trading. Do not enable live mode, change an account, start automated trading, or resume entries without explicit instructions from the account owner.

## AETHER-V10 Native Autonomous Kernel (Rust + Go, Playbook v10.0)
- Read [PLAYBOOK_V10.md](PLAYBOOK_V10.md) for full operational rules: dual-layer equity/margin risk sizing (`1x–5x` isolated, `<= 20%` margin loss, `<= 70%` total margin, `<= 12%` open risk, `<= 9%` crypto-beta, `8%/12%/15%/20%` DD tiers & `36h` 2-SL breaker), 3-family opportunity engine (`BREAKOUT` / `CONTINUATION` / `REVERSAL`), zero partial profit-taking (`100%` runner + monotonic SL ratchets + split-child SL sync + proactive admit-wrong exits), causal `4H/24H/regime_shift` self-evolution with shadow/rollback, and headless zero-conversation autonomy.
- Native binaries: `./bin/v9-daemon` (headless autonomous trader, 4H/24H evolution scheduler, 1s exit/SL guardian + `:3888` dashboard server), `./bin/v9` (AI/operator CLI: `status`, `brief`, `scan`, `open`, `close`, `sl`, `profile`, `resume`, `evolve`, `sync`, `wait`, `bench`), and `./bin/v9-kernel` (pure-std Rust signal, exit, risk & WFO kernel).
