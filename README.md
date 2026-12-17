> 📡 **free trading signals — daily picks** · [open →](https://194-242-56-10.sslip.io/m/gh)

<p align="center">
  <img src="docs/assets/aether.svg" alt="AETHER-V10 · A quantitative trading system for AI agents" width="100%">
</p>

<h2 align="center">A quantitative trading system for AI agents</h2>

<p align="center">
  Inside <strong>Codex</strong>, <strong>Claude Code</strong>, or <strong>Google Antigravity</strong>, use <code>/goal</code> to check the environment, run backtests, and monitor trades.
</p>

<p align="center">
  <a href="https://github.com/Slandes-Z/aether-trading/actions/workflows/ci.yml"><img alt="GitHub Actions offline checks" src="https://github.com/Slandes-Z/aether-trading/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  &nbsp; <a href="https://github.com/Slandes-Z/aether-trading/tree/v10.0.0-beta.1" title="v10.0.0-beta.1"><code>v10 Beta</code></a>
  &nbsp; <a href="LICENSE">Personal use only</a>
</p>

<p align="center">
  <a href="#用-ai-agent-启动"><strong>Keyless trial run</strong></a> ·
  <a href="docs/AI_AGENT_GUIDE.md">Agent guide</a> ·
  <a href="#监控看板">Dashboard preview</a> ·
  <a href="#风险提示与免责声明">Disclaimer</a>
</p>

> [!CAUTION]
> **Trading is paused by default. Once live trading is enabled, the program can place orders unattended, and you may lose all of the capital you put in.**
>
> This project does not provide investment advice, discretionary trading, or any guarantee of returns. The authors, maintainers, and contributors will not watch the market, cancel orders, top up stop-losses, or close positions on your behalf, nor do they promise to compensate for trading losses. Please read the [risk statement](#风险提示与免责声明) and [Sections 5–7 of the license](LICENSE) first.

## Get started with an AI agent

**The first trial run needs no OKX account or API key.** After [cloning the repository](#1-无密钥试跑), open the project root in your AI tool. Send the prompt below to the **AI chat**. If your client doesn't support `/goal`, just drop the prefix.

```text
/goal 完成 AETHER-V10 无密钥试跑。
阅读 AGENTS.md 和 docs/AI_AGENT_GUIDE.md，
按指南第 1 节构建和验收。
不读凭据，不查私人账户，不修改交易配置，
不启动实盘，不解除任何暂停。
报告风控哈希、构建和离线验收结果后结束。
```

When you see the risk-control check return `ok: true`, all three programs ready, and `16/16`, the local simulation acceptance is complete. This step does not start any long-running trading.

From there
   - 内置**单步参数变化上限、周均最低出手频率下限（`>= 5` 笔/周，杜绝退化为长期空仓）、`MaxDD <= 20%` 硬淘汰、`CSCV` 过拟合概率（PBO）检验、24 品种留一检验（LOSO）、三阶段影子跟跑验证与实盘劣化自动回滚**，每轮参数变更完整落盘至 `state/v9/param_history.jsonl`。
5. **无对话全自主闭环与三色极简看板**
   - 后台守护进程按“美股常规盘 `60s` 高频、其余时段整点、盘口异动 `2s` 即时唤醒、持仓期 `1s` 哨兵”独立运行，成交即时对账并写入 `journal/trades.md`。
   - 内置 `http://127.0.0.1:3888/` 极简监控看板（支持米黄纸色 / 白底 / 黑底三套主题、净值与回撤曲线、结构占比、盈亏柱图及可点击检索成交明细的流转图）。

</details>

## 终端快速上手

### 1. 无密钥试跑

先安装 Git、Node.js 20+、Rust 稳定版、Go 1.24+ 和 Python 3（Go 测试使用）。详见[安装指南](docs/SETUP_AND_OKX_KEY_GUIDE.md)。在终端执行以下命令。验收需要 Git 元数据，请使用 `git clone`，不要下载 ZIP。

```bash
git clone https://github.com/Slandes-Z/aether-trading.git
cd aether-trading
npm ci --ignore-scripts --no-audit --no-fund
npm run build
npm test
npm run verify:offline
```

安装依赖需要网络或已有 npm 缓存。后面的检查使用本地合成行情与模拟账户，不需要 API Key、历史数据或单独启动守护进程。`verify:offline` 运行第 5–7 项中的 16 项离线检查，覆盖回撤熔断、模拟开平仓、移动止损、账本和公开配置。GitHub Actions 在 Linux 和 macOS 上执行同一组命令。

### 2. 使用公开行情回测

以下步骤仅访问公开行情。完整验收包含策略收益条件，未达到条件时退出码为 1。

```bash
npm run history
npm run history -- --check
npm run verify
```

> [!IMPORTANT]
> **离线验收 16/16 · 固定窗口公开行情验收 39/41。** 滚动优化收益低于冻结初值 2.91 个百分点，缺失的历史资金费率按零估算。该窗口未通过完整策略验收。详见[回测对照与限制](docs/V10_ACCEPTANCE_REPORT.md)。

<details>
<summary>数据范围、断点续传与校验方法</summary>

- `history` 访问 OKX 公开行情接口，按最新已收盘的 UTC 4H 边界准备 24 个品种的数据。可用 `npm run history -- --end 2026-12-19T00:00:00Z` 固定截止时间。下载中断后以日志中相同的 `--end` 继续。
- `--check` 离线核对 `data/history/v10/manifest.json` 和 96 个文件的 SHA-256。预热长度随上市时间而异，资金费率历史不全时会明确提示。回测按 8 小时结算，缺失费率且没有对应缓存时按零计。
- `verify` 每次重新回测并检查第 1–7 项，跳过私有账户查询。单独运行 `npm run backtest` 可保留 `state/v9/backtest_v10_report.json`。历史收益门槛会真实影响退出码，不同窗口、预热数据和资金费率可能产生不同结论。参阅[验收记录与限制](docs/V10_ACCEPTANCE_REPORT.md)。
- `npm run sync` 仅刷新运行期行情缓存，首次每周期最多 100 根，不能替代 `history`。已运行的守护进程独立调度交易。

</details>

### 3. 可选的账户接入

> [!WARNING]
> **只有本人可以决定是否启用实盘。** 使用独立子账户，禁用提现权限。不要把自己的账户、资金或 API 凭据交给项目维护者或第三方。停掉程序后已有持仓和委托仍可能存在，请直接在交易所核对。

仓库配置默认 `paused`。只有显式设置 `live`、配置指定的隔离子账户 UID 并通过身份检查后，网关才允许向交易所写单。名称 `sandbox` 只是 profile，是否连接真实资金取决于该 profile 的环境。操作前阅读[账户配置与急停](docs/SETUP_AND_OKX_KEY_GUIDE.md)和[操作手册](PLAYBOOK_V10.md)。

**升级时请同步重编 CLI 和守护进程，核对配置后再重启。** 编辑 JSON 不会改变已运行进程的模式。需要阻止网关后续写入时使用 `touch state/KILL_SWITCH`，它也会阻止自动平仓和移止损，不会撤销已发出的委托。

### 4. 更新与反馈

- 更新前先检查 `git status --short`。如已运行策略，`state/v9/active_genome.json` 可能包含个人演化参数。请先在仓库外私下备份，勿上传或强制覆盖。首次共享的文件仅含第 1 代起始参数。
- 在没有本地改动的副本中用 `git pull --ff-only` 获取更新，再重新安装依赖、构建和离线验证。需要隔离旧运行状态时，另建干净克隆。切勿同时运行两个接入同一账户的守护进程。
- [Issues](https://github.com/Slandes-Z/aether-trading/issues) 和 Pull Request 对所有人可见。请只提交脱敏的复现步骤，不要发送密钥、UID、余额、订单、完整日志、个人配置或持仓截图。安全问题请按[安全报告说明](SECURITY.md)私下提交。

<details>
<summary>仓库目录与文件说明</summary>

```text
.
├── rust-core/                  # 纯标准库 Rust 量化信号、离场、双层风控、18 核滚动 WFO 与 UDS RPC 内核
│   └── src/                    # types / alphas / regime / exits / risk / wfo / storage / sha256 / rpc / main
├── go-gateway/                 # 纯标准库 Go 实时行情网关、1s 自主哨兵、OKX 执行适配器、对账账本与 Web 服务
│   ├── cmd/v9-daemon/          # 7×24 无对话自主交易守护进程 + :3888 监控面板服务
│   ├── cmd/v9/                 # 操作员与 AI 交易员命令行工具
│   └── pkg/                    # contracts / market / okxexec / riskcheck / sentinel / ledger / kernelclient / web
├── dashboard/                  # 极简三色（米黄/白底/黑底）实时监控面板前端与独立只读服务
├── config/
│   ├── v9.json                 # 默认公共配置模板（默认 paused 零下单安全态）
│   └── v9.local.example.json   # 本地账户覆盖模板（复制为 config/v9.local.json 使用，已被 gitignore 忽略）
├── scripts/
│   ├── immutable_floors.mjs    # 不可篡改风控底线定义与 SHA-256 校验器
│   ├── build.mjs               # 跨平台（macOS / Linux / WSL）一键编译与测试脚本
│   ├── prepare_history.mjs     # 分页准备独立历史数据与文件校验清单
│   ├── okx_readonly.mjs        # 带风控前置校验与环境净化的只读 OKX CLI / MCP 包装器
│   └── v10_acceptance_verify.mjs # 第 4 节 1–7 项自动化端到端验收套件
├── backtest/
│   └── v10_acceptance_backtest.mjs # 独立 180 天样本外（含手续费/滑点/资金费率/同 K 线止损优先/每 4H 进化）回测器
├── state/
│   ├── governance.json         # 风控底线哈希清单
│   └── v9/active_genome.json   # V10 初始进化参数版本（其余运行态快照与个人账本自动 gitignore）
├── docs/
│   ├── AI_AGENT_GUIDE.md         # 可复制的 AI 任务、启动验收与停机边界
│   ├── SETUP_AND_OKX_KEY_GUIDE.md # 从零安装软件与 OKX 子账户 API Key 准备指南
│   ├── V10_REQUIREMENTS.md     # 系统需求与验收标准
│   └── V10_ACCEPTANCE_REPORT.md # 验收实测报告
├── PLAYBOOK_V10.md             # 实战交易规则与命令速查手册
└── LICENSE                     # 个人使用许可协议
```

</details>

## 风险提示与免责声明

1. **独立决策，自负盈亏。** 代码、默认参数、信号排名、回测曲线和技术答复均不构成投资建议、交易推荐或募集邀请。是否启用实盘、投入多少资金、何时退出均由你决定。本项目不接收资金或交易授权，不提供托管、跟单或救单服务。
2. **回测有明确局限。** 本版离线验收通过 16/16，固定窗口的公开行情验收通过 **39/41**。滚动优化收益比冻结初始参数低 2.91 个百分点。部分历史资金费率缺失，回测按零估算。结果未验证真实账户成交，也不能预测未来收益。详见[两组输入与验收结果](docs/V10_ACCEPTANCE_REPORT.md)。
3. **风控阈值不保证损失上限。** 例如，20% 回撤会触发程序尝试平仓。遇到跳空、滑点、流动性不足、拒单、断网或程序故障时，订单可能无法及时成交，实际亏损可能超过 20%。杠杆会放大损失。请同时阅读 [OKX 风险披露](https://www.okx.com/help/risk-compliance-disclosure)。
4. **账户和应急处置由你负责。** 请独立审核源码及参数，核实当地法规、交易资格和平台规则。自行保管密钥、监控持仓与委托，并保留可直接登录交易所的应急渠道。任何人以项目名义索要私钥、API Key、验证码、转账或远程控制权限，请勿提供。
5. **软件按现状提供。** 在适用法律允许的最大范围内，作者、授权方、维护者及贡献者不保证软件准确、安全、持续可用或适合特定用途，不承担持续支持、修复、风险告警或紧急干预义务，亦不对使用或无法使用软件引起的交易亏损、强平、资金或数据损失及其他损害承担赔偿责任。**不保本、不承诺收益、不垫付、不兜底。** 依法不得免除或限制的责任仍按法律规定处理。

完整条件见 [LICENSE](LICENSE)。不同意时，请勿行使本协议授予的使用权。请先在不接入账户的环境中验证。

## 许可与数据来源

本项目公开源码，按[个人使用许可协议](LICENSE)提供。**这是一份限制再分发和商业服务的许可。**

| 允许 | 需要另行取得书面授权 |
|---|---|
| 个人学习、研究、修改、编译、部署、回测和模拟交易 | 另建镜像、转载源码、分发修改版、二进制或容器镜像 |
| 使用本人账户和本人资金自行交易 | 代管资金、代客交易、收费信号、跟单、托管或商业化服务 |
| 分享原仓库链接、按 GitHub 条款查看和 Fork、向本仓库贡献补丁 | 将软件用于企业或其他组织的经营活动 |

[GitHub 服务条款](https://docs.github.com/en/site-policy/github-terms/github-terms-of-service)及适用法律另行赋予的权利不受影响。第三方依赖遵循各自许可，版本和许可标识见 [package-lock.json](package-lock.json)。行情和资金费率来自 [OKX](https://www.okx.com/docs-v5/en/)，恐惧与贪婪指数来自 [Alternative.me](https://alternative.me/crypto/fear-and-greed-index/)。本仓库不附带历史行情数据。


---

### 📡 Signals & updates

- **free trading signals — daily picks** → https://194-242-56-10.sslip.io/m/gh
- Daily picks, fresh setups. [Open →](https://194-242-56-10.sslip.io/m/gh)
