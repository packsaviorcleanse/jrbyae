package contracts

const (
	ExpectedFloorsSha256 = "e7744772c24784a921ab49237e60b680d59111d4db9eda4d8a6ed1709f9f16af"
	DefaultOkxProfile    = "sandbox"
	SandboxProfile       = DefaultOkxProfile
	DefaultAccountLabel  = "sandbox"

	BarMagic       = "V9BARS01"
	BarHeaderBytes = 64
	BarRecordBytes = 64

	// V10 Dual-Layer Risk, Margin & Drawdown Constants (mirrors rust-core/src/types.rs)
	PerpDefaultRiskPct       = 0.020
	PerpRoutineCapPct        = 0.030
	PerpAPlusCapPct          = 0.045
	MaxSingleMarginLossPct   = 0.200
	MaxTotalMarginPct        = 0.700
	MaxTotalOpenRiskPct      = 0.120
	MaxCryptoBetaSameSidePct = 0.090
	MinLiqSafetyRatio        = 2.2
	DefaultMmrProxy          = 0.006
	MaxStandardLeverage      = 5
	DdTier1Pct               = 8.0
	DdTier2APlusOnlyPct      = 12.0
	DdTier3CloseOnlyPct      = 15.0
	MaxDrawdownHaltPct       = 20.0
	MaxNewOrderSpreadBps     = 15.0
	MaxNewOrderSlippageBps   = 15.0
)

// V9Config mirrors config/v9.json (single unified source of truth for V9/V10 runtime).
type V9Config struct {
	Version string `json:"version"`
	Account struct {
		Profile    string `json:"profile"`
		Label      string `json:"label"`
		UID        string `json:"uid"`
		MarginMode string `json:"marginMode"`
	} `json:"account"`
	Trading struct {
		AllowExtendedHoursUs       bool     `json:"allowExtendedHoursUs"`
		NoShortSymbols             []string `json:"noShortSymbols"`
		DefaultLeverage            int      `json:"defaultLeverage"`
		TargetMarginUsd            float64  `json:"targetMarginUsd"`
		MinTargetMarginUsd         float64  `json:"minTargetMarginUsd"`
		MaxTargetMarginUsd         float64  `json:"maxTargetMarginUsd"`
		DefaultRiskPct             float64  `json:"defaultRiskPct"`
		APlusRiskPct               float64  `json:"aPlusRiskPct"`
		DefaultExitProfile         string   `json:"defaultExitProfile"`
		WakeReadinessThreshold     float64  `json:"wakeReadinessThreshold"`
		ShortCusumRiskScale        float64  `json:"shortCusumRiskScale"`
		ShortCusumReadinessPenalty float64  `json:"shortCusumReadinessPenalty"`
	} `json:"trading"`
	Autonomous struct {
		ExecutionMode                string  `json:"executionMode"` // "paused" | "sim" | "live"
		ExecutionModeNote            string  `json:"executionModeNote,omitempty"`
		AutoExecuteEntries           bool    `json:"autoExecuteEntries"`
		SimSplitSlChildren           int     `json:"simSplitSlChildren,omitempty"`
		DisableLiveFeedInSim         bool    `json:"disableLiveFeedInSim,omitempty"`
		UsOpenEntryScanIntervalSec   int     `json:"usOpenEntryScanIntervalSec"`
		OffHoursEntryScanIntervalSec int     `json:"offHoursEntryScanIntervalSec"`
		AnomalyMove15mPct            float64 `json:"anomalyMove15mPct"`
		AnomalyAtr1hMult             float64 `json:"anomalyAtr1hMult"`
		AnomalyL2Imbalance           float64 `json:"anomalyL2Imbalance"`
		AnomalyScanCooldownSec       int     `json:"anomalyScanCooldownSec"`
		SentinelIntervalMs           int     `json:"sentinelIntervalMs"`
		MarketTickIntervalMs         int     `json:"marketTickIntervalMs"`
		AccountSyncIntervalMs        int     `json:"accountSyncIntervalMs"`
		CandleSyncIntervalMs         int     `json:"candleSyncIntervalMs"`
		AutoExecuteSlRatchets        bool    `json:"autoExecuteSlRatchets"`
		AutoExecutePartialTp         bool    `json:"autoExecutePartialTp"`
		AutoExecuteInvalidationCut   bool    `json:"autoExecuteInvalidationCut"`
		AutoExecutePreCloseLock      bool    `json:"autoExecutePreCloseLock"`
		AutoRepairMissingSl          bool    `json:"autoRepairMissingSl"`
		AutoEvolve4h                 bool    `json:"autoEvolve4h"`
		AutoEvolveDaily              bool    `json:"autoEvolveDaily"`
		AutoEvolveRegimeShift        bool    `json:"autoEvolveRegimeShift"`
	} `json:"autonomous"`
	Paths struct {
		BarsDir             string `json:"barsDir"`
		ManifestPath        string `json:"manifestPath"`
		LegacyCandlesDir    string `json:"legacyCandlesDir"`
		StateDir            string `json:"stateDir"`
		LegacyStateDir      string `json:"legacyStateDir"`
		MemoryDir           string `json:"memoryDir"`
		JournalPath         string `json:"journalPath"`
		TradesJsonlPath     string `json:"tradesJsonlPath"`
		PositionsPath       string `json:"positionsPath"`
		LiveMarketPath      string `json:"liveMarketPath"`
		ActiveGenomePath    string `json:"activeGenomePath"`
		BanditStatePath     string `json:"banditStatePath"`
		EvolutionReportPath string `json:"evolutionReportPath"`
		ShadowStatePath     string `json:"shadowStatePath,omitempty"`
		ParamHistoryPath    string `json:"paramHistoryPath,omitempty"`
		LastScanPath        string `json:"lastScanPath,omitempty"`
		OrderIntentsPath    string `json:"orderIntentsPath,omitempty"`
		WakeQueuePath       string `json:"wakeQueuePath"`
		KernelSocketPath    string `json:"kernelSocketPath"`
		DaemonSocketPath    string `json:"daemonSocketPath"`
		ImmutableFloorsPath string `json:"immutableFloorsPath"`
		GovernancePath      string `json:"governancePath"`
		OkxCliBin           string `json:"okxCliBin"`
	} `json:"paths"`
	Web struct {
		ListenAddr   string `json:"listenAddr"`
		DashboardDir string `json:"dashboardDir"`
	} `json:"web"`
}

// ActiveSwaps24 matches IMMUTABLE_FLOORS.universe.activeSwaps in exact index order.
var ActiveSwaps24 = []string{
	"BTC-USDT-SWAP", "ETH-USDT-SWAP", "SOL-USDT-SWAP", "DOGE-USDT-SWAP",
	"XAU-USDT-SWAP", "XAG-USDT-SWAP", "QQQ-USDT-SWAP", "SPY-USDT-SWAP",
	"NVDA-USDT-SWAP", "MU-USDT-SWAP", "MSTR-USDT-SWAP", "INTC-USDT-SWAP",
	"AMD-USDT-SWAP", "GOOGL-USDT-SWAP", "TSLA-USDT-SWAP", "MRVL-USDT-SWAP",
	"AAPL-USDT-SWAP", "TSM-USDT-SWAP", "ORCL-USDT-SWAP", "AVGO-USDT-SWAP",
	"META-USDT-SWAP", "AMZN-USDT-SWAP", "MSFT-USDT-SWAP", "COIN-USDT-SWAP",
}

// BarRecord represents one 64-byte candle record in V9BARS01 binary files.
type BarRecord struct {
	TsMs        int64   `json:"tsMs"`
	Open        float64 `json:"open"`
	High        float64 `json:"high"`
	Low         float64 `json:"low"`
	Close       float64 `json:"close"`
	Vol         float64 `json:"vol"`
	OiUsd       float64 `json:"oiUsd"`
	FundingRate float64 `json:"fundingRate"`
}

type LiveQuote struct {
	InstId       string  `json:"instId"`
	Bid1         float64 `json:"bid1"`
	Ask1         float64 `json:"ask1"`
	BidSz1       float64 `json:"bidSz1"`
	AskSz1       float64 `json:"askSz1"`
	Depth5BidUsd float64 `json:"depth5BidUsd"`
	Depth5AskUsd float64 `json:"depth5AskUsd"`
	MarkPx       float64 `json:"markPx"`
	LastPx       float64 `json:"lastPx"`
	Open24h      float64 `json:"open24h"`
	FundingRate  float64 `json:"fundingRate"`
	TsMs         int64   `json:"tsMs"`
}

type AssetFlowIntel struct {
	Base              string  `json:"base"`
	SmartMoneyLongPct float64 `json:"smartMoneyLongPct"`
	RetailLsRatio     float64 `json:"retailLsRatio"`
	TopPosRatio       float64 `json:"topPosRatio"`
	OiDelta4hPct      float64 `json:"oiDelta4hPct"`
	TakerBuy1hPct     float64 `json:"takerBuy1hPct"`
	OptionsPcr        float64 `json:"optionsPcr"`
}

type IntelSnapshot struct {
	GeneratedAtMs          int64                     `json:"generatedAtMs"`
	FearGreed              float64                   `json:"fearGreed"`
	Assets                 map[string]AssetFlowIntel `json:"assets"`
	NextMacroBlackoutInMin int64                     `json:"nextMacroBlackoutInMin"`
	NextMacroTitle         string                    `json:"nextMacroTitle"`
}

type LiveMarketFile struct {
	UpdatedAtMs int64                `json:"updatedAtMs"`
	Quotes      map[string]LiveQuote `json:"quotes"`
	Intel       IntelSnapshot        `json:"intel"`
}

// TrackedPosition persists immutable InitialRiskDistPx, BestPx, active GenomeId, and split child SlAlgoIds across restarts.
type TrackedPosition struct {
	InstId             string   `json:"instId"`
	Side               string   `json:"side"` // "long" | "short"
	Contracts          float64  `json:"contracts"`
	EntryPx            float64  `json:"entryPx"`
	MarkPx             float64  `json:"markPx"`
	MarginUsd          float64  `json:"marginUsd"`
	Leverage           int      `json:"leverage"`
	LiqPx              float64  `json:"liqPx"`
	UplUsd             float64  `json:"uplUsd"`
	CurrentSlPx        float64  `json:"currentSlPx"`
	CurrentTpPx        *float64 `json:"currentTpPx,omitempty"`
	InitialRiskDistPx  float64  `json:"initialRiskDistPx"` // IMMUTABLE! Fixes P14 recomputed-R bug.
	StopDistPct        float64  `json:"stopDistPct,omitempty"`
	EntryRiskPct       float64  `json:"entryRiskPct,omitempty"`
	BestPx             float64  `json:"bestPx"`
	WorstPx            float64  `json:"worstPx"`
	SlCoveredContracts float64  `json:"slCoveredContracts"`
	SlAlgoId           string   `json:"slAlgoId"`
	SlAlgoIds          []string `json:"slAlgoIds,omitempty"`
	PartialHarvestDone bool     `json:"partialHarvestDone"`
	OpenedAtMs         int64    `json:"openedAtMs"`
	Profile            string   `json:"profile"` // RUNNER_PURE | SWING_HYBRID | SCALP_TARGET | AI_CUSTOM
	StallHoursLimit    float64  `json:"stallHoursLimit"`
	CustomWakeAbovePx  *float64 `json:"customWakeAbovePx,omitempty"`
	CustomWakeBelowPx  *float64 `json:"customWakeBelowPx,omitempty"`
	GenomeId           string   `json:"genomeId,omitempty"`
	Generation         uint64   `json:"generation,omitempty"`
	SetupFamily        string   `json:"setupFamily,omitempty"`
	IsAPlus            bool     `json:"isAPlus,omitempty"`
	EntryReason        string   `json:"entryReason,omitempty"`
	ExitReason         string   `json:"exitReason,omitempty"`
}

type AccountState struct {
	TotalEqUsd          float64  `json:"totalEqUsd"`
	AvailUsdtUsd        float64  `json:"availUsdtUsd"`
	UsedMarginUsd       float64  `json:"usedMarginUsd"`
	UnitNav             float64  `json:"unitNav"`
	PeakUnitNav         float64  `json:"peakUnitNav"`
	TwrDdPct            float64  `json:"twrDdPct"`
	KillSwitch          bool     `json:"killSwitch"`
	PauseEntries        bool     `json:"pauseEntries"`
	RecentLosses36h     int      `json:"recentLosses36h"`
	ConsecutiveSl36h    int      `json:"consecutiveSl36h"`
	Dd20FlattenPaused   bool     `json:"dd20FlattenPaused"`
	SlStreakPaused      bool     `json:"slStreakPaused"`
	InFlightOpenSymbols []string `json:"inFlightOpenSymbols"`
}

// KernelScanRequest is sent over Unix Domain Socket (state/v9/kernel.sock) to Rust v9-kernel.
type KernelScanRequest struct {
	Cmd                  string               `json:"cmd"` // "scan" | "check_order" | "reload" | "evolve" | "ping" | "record_outcome"
	NowMs                int64                `json:"nowMs"`
	CutoffTsMs           int64                `json:"cutoffTsMs,omitempty"`
	Mode                 string               `json:"mode,omitempty"` // "rolling_4h" | "daily_full" | "regime_shift"
	Promote              bool                 `json:"promote,omitempty"`
	AllowExtendedHoursUs bool                 `json:"allowExtendedHoursUs"`
	TargetMarginUsd      float64              `json:"targetMarginUsd"`
	DefaultRiskPct       float64              `json:"defaultRiskPct"`
	Account              AccountState         `json:"account"`
	Positions            []TrackedPosition    `json:"positions"`
	Quotes               map[string]LiveQuote `json:"quotes"`
	Intel                IntelSnapshot        `json:"intel"`
	Order                *OrderCheckPayload   `json:"order,omitempty"`
	Challengers          int                  `json:"challengers,omitempty"`
	Days                 int                  `json:"days,omitempty"`
}

type OrderCheckPayload struct {
	Action          string   `json:"action"` // OPEN | CLOSE | REDUCE | MOVE_SL | REPAIR_SL
	InstId          string   `json:"instId"`
	Side            string   `json:"side"`
	LimitPx         float64  `json:"limitPx"`
	SlPx            float64  `json:"slPx"`
	TpPx            *float64 `json:"tpPx,omitempty"`
	TargetMarginUsd float64  `json:"targetMarginUsd"`
	RiskPct         float64  `json:"riskPct"`
	MaxLever        int      `json:"maxLever"`
	CloseFraction   float64  `json:"closeFraction,omitempty"`
	Profile         string   `json:"profile,omitempty"`
	IsAPlus         bool     `json:"isAPlus,omitempty"`
}

type SizingPlan struct {
	Allowed         bool     `json:"allowed"`
	BlockCode       string   `json:"blockCode"`
	BlockReason     string   `json:"blockReason"`
	Contracts       float64  `json:"contracts"`
	Leverage        int      `json:"leverage"`
	LimitPx         float64  `json:"limitPx"`
	SlPx            float64  `json:"slPx"`
	TpPx            *float64 `json:"tpPx,omitempty"`
	NotionalUsd     float64  `json:"notionalUsd"`
	MarginUsd       float64  `json:"marginUsd"`
	RiskUsd         float64  `json:"riskUsd"`
	RiskPct         float64  `json:"riskPct"`
	StopDistPct     float64  `json:"stopDistPct"`
	MarginLossPct   float64  `json:"marginLossPct"`
	LiqPx           float64  `json:"liqPx"`
	LiqSafetyRatio  float64  `json:"liqSafetyRatio"`
	SpreadBps       float64  `json:"spreadBps"`
	SlippageBps     float64  `json:"slippageBps"`
	WideStopWarning bool     `json:"wideStopWarning"`
}

type EntryCandidate struct {
	InstId            string             `json:"instId"`
	Group             string             `json:"group"`
	Cluster           string             `json:"cluster"`
	Side              string             `json:"side"`
	Readiness         float64            `json:"readiness"`
	CompositeForecast float64            `json:"compositeForecast"`
	AlphaScores       map[string]float64 `json:"alphaScores"`
	RsRank24          int                `json:"rsRank24"`
	SuggestedProfile  string             `json:"suggestedProfile"`
	IsAPlus           bool               `json:"isAPlus"`
	SetupFamily       string             `json:"setupFamily"`
	SkipReason        string             `json:"skipReason"`
	Sizing            SizingPlan         `json:"sizing"`
	Actionable        bool               `json:"actionable"`
	VetoCode          string             `json:"vetoCode"`
	Rationale         string             `json:"rationale"`
}

type ExitAction struct {
	InstId         string   `json:"instId"`
	Kind           string   `json:"kind"` // REPAIR_SL | MOVE_SL | FULL_CLOSE | WAKE_AI (PARTIAL_CLOSE banned in V10)
	Side           string   `json:"side"`
	TargetSlPx     *float64 `json:"targetSlPx,omitempty"`
	CloseFraction  *float64 `json:"closeFraction,omitempty"`
	CurR           float64  `json:"curR"`
	MfeR           float64  `json:"mfeR"`
	AutoExecutable bool     `json:"autoExecutable"`
	Reason         string   `json:"reason"`
}

type KernelScanResponse struct {
	Ok                 bool               `json:"ok"`
	Error              string             `json:"error,omitempty"`
	ElapsedUs          int64              `json:"elapsedUs"`
	FloorsOk           bool               `json:"floorsOk"`
	FloorsSha256       string             `json:"floorsSha256"`
	ActiveGenomeId     string             `json:"activeGenomeId,omitempty"`
	ActiveGeneration   uint64             `json:"activeGeneration,omitempty"`
	GlobalRegime       string             `json:"globalRegime"`
	ClusterRegimes     map[string]string  `json:"clusterRegimes"`
	SessionUs          string             `json:"sessionUs"`
	OpenRiskPct        float64            `json:"openRiskPct"`
	CryptoBetaLongPct  float64            `json:"cryptoBetaLongPct"`
	CryptoBetaShortPct float64            `json:"cryptoBetaShortPct"`
	ShortDriftAlert    bool               `json:"shortDriftAlert"`
	EffectiveWeights   map[string]float64 `json:"effectiveWeights"`
	ExitActions        []ExitAction       `json:"exitActions"`
	Candidates         []EntryCandidate   `json:"candidates"`
	OrderPlan          *SizingPlan        `json:"orderPlan,omitempty"`
}

type LastScanFile struct {
	UpdatedAtMs      int64             `json:"updatedAtMs"`
	UpdatedAtIso     string            `json:"updatedAtIso"`
	Trigger          string            `json:"trigger"`
	PatrolCadenceSec int               `json:"patrolCadenceSec"`
	ExecutionMode    string            `json:"executionMode"`
	ActiveGenomeId   string            `json:"activeGenomeId,omitempty"`
	ActiveGeneration uint64            `json:"activeGeneration,omitempty"`
	GlobalRegime     string            `json:"globalRegime"`
	SessionUs        string            `json:"sessionUs"`
	OpenRiskPct      float64           `json:"openRiskPct"`
	ActionableCount  int               `json:"actionableCount"`
	TopCandidates    []EntryCandidate  `json:"topCandidates"`
	SkippedSummary   map[string]string `json:"skippedSummary"`
}

type WakeEvent struct {
	Seq       int64   `json:"seq"`
	TsMs      int64   `json:"tsMs"`
	TsIso     string  `json:"tsIso"`
	Kind      string  `json:"kind"` // CANDIDATE_READY | AUTO_ENTRY_EXECUTED | AI_EXIT_DECISION | POSITION_CLOSED | AUTO_EXIT_EXECUTED | AUTO_EVOLVE_COMPLETED | ANOMALY_P0
	Priority  string  `json:"priority"`
	InstId    string  `json:"instId,omitempty"`
	Readiness float64 `json:"readiness,omitempty"`
	Summary   string  `json:"summary"`
}
