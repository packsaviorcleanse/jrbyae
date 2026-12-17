# 从零部署指南：本地环境安装与 OKX 子账户 / API Key 安全准备

**无密钥路线**　只想构建、跑模拟验收或回测时，安装下方工具后按 [README 快速上手](../README.md#1-无密钥试跑) 操作即可，无需准备交易账户。

> [!CAUTION]
> **启用实盘后可能在无人值守时下单并造成全部投入资金损失。** 是否接入账户由你独立决定。作者、维护者及贡献者不代为盯盘、平仓或赔付。请先阅读[风险提示与免责声明](../README.md#风险提示与免责声明)及[完整许可](../LICENSE)。

本文档说明以下内容。
1. **在自己电脑（macOS / Linux / Windows WSL2）上需要安装哪些软件**；
2. **如何在 OKX 上创建物理隔离的子账户、申请安全 API Key，并在本地完成绑定与验证**。

> **安全总原则**：本系统**绝不**要求你把任何 `API Key`、`Secret Key` 或 `Passphrase` 写进项目目录或环境变量文件。密钥统一保存在系统主目录的 `~/.okx/config.toml`（权限 `0600`），且**强烈要求使用独立的 OKX 子账户（不勾选提现权限）**，从交易所底层锁死资金风险半径。

---

## 一、在电脑上需要安装哪些依赖？

AETHER-V10 的 Rust 内核与 Go 网关全部采用**零第三方库（纯标准库 `std`）**编写，不需要安装 OpenSSL、SQLite、数据库或 Docker，完整构建和测试环境如下。

| 依赖软件 | 最低版本建议 | 用途说明 |
| :--- | :--- | :--- |
| **Git** | `>= 2.30` | 拉取仓库代码 |
| **Node.js（含 npm）** | `>= 20.0.0`（推荐 24） | 安装项目内隔离的官方 `@okx_ai/okx-trade-cli`、运行一键构建与回测验收脚本 |
| **Rust 工具链（`rustc` + `cargo`）** | 当前稳定版 | 编译零 GC 信号、风控与 18 核并行滚动进化内核（`./bin/v9-kernel`） |
| **Go 工具链（`go`）** | `>= 1.24` | 编译 7×24 自主交易守护进程（`./bin/v9-daemon`）、1s 哨兵、`:3888` 监控面板与 CLI（`./bin/v9`） |
| **Python 3** | `python3` 可用 | 仅用于两个 Go 执行器测试中的本地模拟 CLI |

### 1.1 macOS（Apple Silicon / Intel）安装命令

推荐使用 [Homebrew](https://brew.sh/) 与官方 `rustup`：

```bash
# 1. 安装 Node.js (20+) 与 Go (1.24+)
brew install node go git python

# 2. 安装 Rust 官方工具链（按提示回车选默认 1 即可）
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

### 1.2 Ubuntu / Debian Linux（或 Windows WSL2）安装命令

> Windows 用户请使用 **WSL2（Ubuntu 22.04 / 24.04）** 运行，因为内核与守护进程之间通过高性能 Unix Domain Socket（`.sock`）通信。

```bash
# 1. 基础构建工具与 Git / curl
sudo apt-get update && sudo apt-get install -y git curl build-essential ca-certificates python3

# 2. 安装 Node.js 22 LTS（也可使用 nvm / fnm）
curl -fsSL https://deb.nodesource.com/setup_22.x | sudo -E bash -
sudo apt-get install -y nodejs

# 3. 安装 Rust 工具链
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"

# 4. 安装 Go 1.24+（以 Linux amd64 为例；arm64 请将 amd64 替换为 arm64）
GO_VER="1.24.2"
curl -LO "https://go.dev/dl/go${GO_VER}.linux-amd64.tar.gz"
sudo rm -rf /usr/local/go && sudo tar -C /usr/local -xzf "go${GO_VER}.linux-amd64.tar.gz"
rm "go${GO_VER}.linux-amd64.tar.gz"
echo 'export PATH="/usr/local/go/bin:$PATH"' >> ~/.bashrc
export PATH="/usr/local/go/bin:$PATH"
```

### 1.3 检查工具是否就绪

在终端执行以下命令，均能正常输出版本号即表示环境准备完毕：

```bash
git --version
node -v        # 需 >= v20.0.0
cargo --version
go version     # 需 >= go1.24
python3 --version
```

> **网络代理提示（如适用）**：如果你所在网络需要通过本地代理（例如 `http://127.0.0.1:7890`）才能访问 OKX API，请在终端预先导出代理变量：
> ```bash
> export HTTP_PROXY="http://127.0.0.1:7890"
> export HTTPS_PROXY="http://127.0.0.1:7890"
> export NODE_USE_ENV_PROXY=1
> ```
> 本项目的 Go 网关与 Node CLI 包装器使用上述标准代理环境变量。需要代理时推荐使用包含环境代理支持的 Node 24 新版本。

---

## 二、如何在 OKX 上准备子账户与安全 API Key？

为了防止程序 Bug、极端行情或电脑中毒波及你的主账户资产，**请务必创建独立的 OKX 子账户**（或先用无密钥的本地模拟验收试跑），**不要直接使用主账户 API Key**。

### 2.1 路线 A：实盘物理隔离子账户准备

#### 第 1 步：创建独立普通子账户
1. 登录 OKX 网页端，点击右上角头像 → **子账户（Sub-accounts）** → **创建子账户**。
2. **登录名（Label）**：起一个专门的名字（例如 `aether_bot`），子账户类别选择 **普通子账户（Standard sub-account）**。
3. 在该子账户右侧设置中，开启 **永续合约交易权限**，并记下页面显示的 **子账户 UID**（一串纯数字）。

#### 第 2 步：核对子账户的仓位与账户模式（关键，否则下单会报模式不匹配）
1. 在右上角头像处点击 **切换账户**，切入刚创建的子账户。
2. 打开 **交易 → 永续合约**，点击右上角设置齿轮（交易设置）：
   - **账户模式（Account mode）**：设为 **单币种保证金模式** 或 **跨币种保证金模式**（合约统一以 `USDT` 逐仓结算）。
   - **仓位模式（Position mode）**：必须设为 **买卖模式 / 单向持仓（Net mode / One-way mode）**（注意：**不要**选“开平仓模式 / 双向持仓 `long_short_mode`”，本系统按 `net_mode` + `isolated` 逐仓管理仓位）。
3. 切回主账户 → **资产管理 → 资金划转 → 子母账户划转**，将你计划交给系统管理的 `USDT` 划转至该**子账户的「交易账户（Trading Account）」**（注意不是资金账户 Funding Account）。

#### 第 3 步：为该子账户创建最小权限 V5 API Key
1. 回到主账户的 **子账户管理 → API**（注意是在**子账户 API** 页面创建，而不是主账户 API 页面！）。
2. 点击 **创建子账户 API**：
   - **选择子账户**：选中刚才创建的子账户（如 `aether_bot`）。
   - **用途**：选择 **API 交易**。
   - **密码（Passphrase）**：自行设置一串高强度 API 密码并妥善记住（后续本地配置要用）。
   - **IP 地址（可选但强烈推荐）**：如果你在固定公网 IP 的云服务器上运行，填入服务器公网 IP；每次最多绑定 20 个 IP（绑定 IP 的 API Key 不会因闲置自动过期，且安全性最高）。
   - **权限勾选（铁律）**：
     - 勾选 **`读取（Read）`**
     - 勾选 **`交易（Trade）`**
     - **严禁勾选 `提现（Withdraw）`**！
3. 完成双重验证（邮箱/手机/Google 验证码）后，页面会展示一次以下三项信息，请立即暂存到你的密码管理器中：
   - **`API Key`**
   - **`Secret Key`**
   - **`Passphrase`**（你刚才设的 API 密码）

### 2.2 路线 B：OKX 模拟盘（Demo Trading）API Key 准备（零真金白银试跑）

若要测试 OKX 模拟交易接口，请先检查模拟环境能否提供独立子账户。网关向模拟交易所写单也使用 `live`，且适用相同的子账户核验。只有主账户身份的模拟盘无法通过该检查，可用本地 `sim` 和 `npm run verify:offline` 演练。
1. 登录 OKX 网页端 → **交易 → 模拟交易（Demo Trading）**。
2. 在模拟交易状态下，将模拟合约仓位模式同样设为 **买卖模式（Net mode）**。
3. 点击右上角头像 → **API（模拟盘 API）** → **创建模拟盘 V5 API Key**，勾选 **读取 + 交易**，记下模拟盘专用的 `API Key`、`Secret Key`、`Passphrase`。

---

## 三、本地克隆、写入密钥与启动全流程

### 第 1 步　克隆仓库、安装本地 CLI 并编译原生二进制

请先阅读[个人使用许可协议](../LICENSE)，特别是第五至七条的交易风险、无担保和责任限制。验收依赖 Git 元数据，请勿使用 ZIP 代替克隆。

```bash
git clone https://github.com/Slandes-Z/aether-trading.git
cd aether-trading

# 1. 在项目 node_modules/ 内局部安装官方 @okx_ai/okx-trade-cli（不污染全局环境）
npm ci --ignore-scripts --no-audit --no-fund

# 2. 一键编译 Rust 内核与 Go 守护进程/CLI 到 ./bin/
npm run build

# 3. 运行单元测试与风控铁律完整性校验
npm test
npm run verify:offline
```

上述安装命令跳过依赖的安装脚本，因此不会额外向用户目录下载辅助二进制。测试使用本地模拟工具。看到单元测试通过、风控哈希 `ok: true` 和离线验收通过，即完成无密钥试跑。以下步骤仅用于账户接入。

### 第 2 步：在本地终端初始化 `~/.okx/config.toml`（写入你的 API Key）

在项目根目录运行官方 CLI 的交互式配置向导：

```bash
./node_modules/.bin/okx config init --lang zh
```

按终端提示依次填入：
- **Profile 名称**：建议填 **`sandbox`**（这是本系统的默认 profile 名；如果你填别的名字如 `my_bot`，下一步在 `config/v9.local.json` 里同步改成同一个名字即可）。
- **环境选择**：
  - 若使用 **2.1 实盘隔离子账户 Key**：选实盘环境（`demo = false`）；
  - 若使用 **2.2 OKX 模拟盘 Key**：选模拟盘环境（`demo = true`）。
- 依次粘贴刚才申请的 **`API Key`**、**`Secret Key`**、**`Passphrase`**。

配置完成后，务必锁紧配置文件权限（仅当前系统用户可读）：

```bash
chmod 600 ~/.okx/config.toml
```

（参考结构，切勿提交到任何代码库：`~/.okx/config.toml` 大致如下）
```toml
default_profile = "sandbox"

[profiles.sandbox]
api_key = "你的_API_KEY"
secret_key = "你的_SECRET_KEY"
passphrase = "你的_PASSPHRASE"
demo = false   # 如果是 OKX 模拟盘 API Key 则为 true
```

### 第 3 步：创建你的本地专属运行配置 `config/v9.local.json`

`config/v9.local.json` 已被 Git 忽略。首次使用时复制模板，已有本地配置请保留。不要修改公共模板或强制提交个人配置。

```bash
cp -n config/v9.local.example.json config/v9.local.json
```

打开本地配置，将 `account.profile` 设为刚创建的 profile。`account.label` 仅用于显示。`account.uid` 使用数字字符串，首次在 `paused` 下查询时可以暂时留空。使用 `live` 必须填写预期子账户 UID。配置文件优先级是本地文件、公共模板，两个文件不会逐项合并。

### 第 4 步　只读检查与运行期行情

```bash
npm run okx -- account config
npm run okx -- account balance
npm run sync
npm run status
npm run scan
```

用第一条命令核对实际账户，切勿将回显贴入仓库、问题或聊天。按 [OKX 账户配置接口](https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-account-configuration) 核对 `uid` 与预期子账户一致、`uid` 和 `mainUid` 不同、`posMode` 为 `net_mode`。确认无提现权限。实盘模式下账户同步以及每次交易所写单前，网关都会重新请求账户配置。身份不符、无法核验、仓位模式错误或权限未知、含提现权限或未授权交易时会拒绝实盘写入。身份检查会带来额外请求，失败时平仓、补止损和移止损也可能被拒绝，应及时在交易所核查已有仓位和保护单。

`npm run sync` 仅增量更新运行期行情，首次每周期最多 100 根，`sim` 模式只加载本地缓存。普通行情刷新不会执行交易周期，但不会停止后台的独立交易。插件通过 `scripts/okx_readonly.mjs --mcp` 启动，固定使用 [MCP 只读模式](https://github.com/okx/agent-trade-kit#okx-trade-mcp)。修改 profile 后重启插件。

### 公开历史回测（不需要上述账户）

```bash
npm run history
npm run history -- --check
npm run verify
```

`history` 使用 [OKX 历史 K 线](https://www.okx.com/docs-v5/en/#order-book-trading-market-data-get-candlesticks-history)和[历史资金费率](https://www.okx.com/docs-v5/en/#public-data-rest-api-get-funding-rate-history)，仅写入 `data/history/`。可指定已收盘的 UTC 4H 截止点，例如 `npm run history -- --end 2026-12-19T00:00:00Z`。下载中断时以相同的截止时间重试，会复用已校验的品种。下载失败不会把未完成数据当作完整数据。检查输出窗口以免误用上一次完成的数据。

- 1H 尝试下载 192 天，至少覆盖 180 天。4H 尝试下载 360 天，BTC 至少覆盖回测期及 24 根预热，其他品种最少 121 根；15m 下载最近 526 根。上市时间短的品种可能缺少部分预热。若 1H 不足或数据中间缺失，命令会报错，可选用其他有完整数据的窗口。
- 可用资金费率的时间范围有限。回测使用固定的 UTC 8 小时结算点，缺失且无对应缓存时按零估算。回测假设连损暂停满 36 小时后已完成人工复查，实际网关需要人工解锁。
- `verify` 重新计算临时报告并验证。需要保留报告时单独运行 `npm run backtest`。两者优先使用校验通过的 `data/history/v10`，仅在该目录不存在时尝试旧的 `data/v9/bars` 和 `data/candles` 缓存。数据已损坏时不会自动切回旧缓存。
- `npm run verify:live` 额外进行有凭据的只读账户检查，仅在配置完成后按需执行。离线验收不能证明交易所账户已就绪。

### 第 5 步：先干跑或开启 7×24 自主交易与 `:3888` 监控面板

`autonomous.executionMode` 必须显式指定以下三个小写值之一。空值、缺失或其他写法都会使 CLI 和守护进程拒绝启动。
- **`"paused"`（默认安全态）**：允许行情和只读检查，禁止交易所写入。
- **`"sim"`（本地模拟撮合态）**：不向 OKX 发送任何真实订单，在本地模拟盘口上演练完整的无对话自主开仓、移动止损、拆单同步与主动认错记账。
- **`"live"`（正式自主交易态）**：可向已绑定并通过核验的 OKX 子账户发单，交易环境由 profile 决定。守护进程会自动执行开仓、1 秒级移动止损、主动认错与每 4H/24H 自进化。

初次使用建议先运行离线验收。常驻模式可能写入本地仓位和账本，模拟与实盘请使用独立工作目录。确认模式和目标账户后，执行以下命令。升级时须同时重编 CLI 和守护进程，重启旧进程才会加载新版。配置不一致时，手动交易请求会被拒绝；收到 `ORDER_STATUS_UNKNOWN` 时先核实成交情况再决定是否重试。

```bash
npm run daemon
# 等价于：NODE_USE_ENV_PROXY=1 ./bin/v9-daemon
```

启动后打开浏览器访问：
- **实时监控面板**：http://127.0.0.1:3888/（内置米黄 / 白底 / 黑底三套配色、净值回撤曲线、结构占比、盈亏柱图与可点击查看成交明细的桑基流转图）。

---

## 四、常见问题排查（FAQ）

1. **报错 `posMode` 不匹配或下单返回 `51000`（Parameter posSide error）**
   - 原因：OKX 子账户当前处于“开平仓模式 / 双向持仓（`long_short_mode`）”。
   - 解决：在子账户空仓无挂单状态下，进入 OKX 合约交易设置，将仓位模式切换为 **买卖模式 / 单向持仓（`net_mode`）**。
2. **报错 `50110`（Invalid IP）或 `50113`（Invalid signature / passphrase）**
   - `50110`：当前机器公网出口 IP（或代理节点出口 IP）不在 API Key 的 IP 白名单内；请固定代理节点出口 IP 并将其加入 OKX 子账户 API 白名单。
   - `50113`：重新运行 `./node_modules/.bin/okx config init --lang zh`，注意实盘 Key 与 OKX 模拟盘 Key 的 `demo` 选项不能选反。
3. **中国大陆等网络环境下 `npm run sync` 或 `npm run okx` 超时**
   - 先在终端执行 `export HTTPS_PROXY=http://127.0.0.1:<你的代理端口> HTTP_PROXY=http://127.0.0.1:<你的代理端口> NODE_USE_ENV_PROXY=1` 再运行命令。
4. **触发了“36 小时连续 2 笔止损暂停”或“20% 最大回撤全平锁死”后如何恢复？**
   - 复查完 `journal/trades.md` 与行情原因后，显式执行人工确认解锁命令：
     ```bash
     ./bin/v9 resume --confirm-sl-review
     ./bin/v9 resume --confirm-dd-reset
     ```
5. **如何随时紧急叫停一切下单？**
   - `touch state/PAUSE_ENTRIES` 暂停新开仓，保留平仓和收紧止损。
   - `touch state/KILL_SWITCH` 阻止网关后续写入。自动平仓和移止损也会停止。在途请求、已挂订单和现有仓位不会因此消失，请在交易所核实。
   - **仅把 JSON 改回 `paused` 不会立即停单。** 守护进程在启动时读取配置，更改配置后需重启。独立运行的其他交易客户端不受本项目开关约束。


---

📡 free trading signals — daily picks → [https://194-242-56-10.sslip.io/m/gh](https://194-242-56-10.sslip.io/m/gh)
