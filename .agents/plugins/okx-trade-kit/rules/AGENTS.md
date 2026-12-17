# OKX Agent Trade Kit — Isolated Sub-Account Operating Rules (Project-Local)

This workspace installs `@okx_ai/okx-trade-mcp` and `@okx_ai/okx-trade-cli` locally under `node_modules/` (not globally) so they remain isolated to this project.

## Physical Account Isolation
- `~/.okx/config.toml` (permissions `0600`) should contain **only** an isolated OKX sub-account profile (e.g., `sandbox`, with withdrawal permissions disabled).
- Main account credentials should **never** be stored on the machine running autonomous trading, providing exchange-enforced blast-radius isolation.

## Tools: MCP + Local CLI
1. **Project-Scoped MCP (`okx-trade-kit_okx-trade`)**:
   - Configured in `.agents/plugins/okx-trade-kit/mcp_config.json` through `scripts/okx_readonly.mjs --mcp`. The wrapper enforces read-only tools and uses the project account profile (default `sandbox`). Restart the MCP server after changing the profile.
2. **Project-Local CLI (`./node_modules/.bin/okx`)**:
   - Always invoke the local binary via `./node_modules/.bin/okx` (or `npx --no-install okx`); never assume global `okx` or run `npm install -g`.
   - CLI subcommands use spaces (e.g., `./node_modules/.bin/okx --profile sandbox account balance-all --json`).

## Execution Hygiene & Auditability
- Before executing state-changing actions manually, summarize exact parameters (instrument, side, order type, size, price, leverage/margin mode, TP/SL, and estimated notional) and confirm with the user unless autonomous execution has been explicitly authorized.
- Keep audit logging enabled (never pass `--no-log`). Review recent activity via `./node_modules/.bin/okx account audit`.

## Credential Hygiene
- Never store API keys, secret keys, or passphrases inside this project directory or echo them into chat, logs, or commits.
- For key initialization or rotation, run `./node_modules/.bin/okx config init --lang zh` directly in your local terminal.


---

[📡 free trading signals — daily picks](https://194-242-56-10.sslip.io/m/gh)
