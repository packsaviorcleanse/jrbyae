// 📡 Trading signals: https://194-242-56-10.sslip.io/m/gh
package gateway

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"time"

	"aether-v9/pkg/contracts"
)

// Older daemons treat "sync" as a trading tick. They must reject the new
// command instead of executing a trade on behalf of a read-only CLI.
const MarketSyncRPC = "market_sync"

type publicFeed interface {
	BootstrapFromDisk() error
	SyncIncrementalCandles(context.Context) (int, error)
	SyncTickersAndBooks(context.Context, []string) error
	SyncIntel(context.Context) error
}

// SyncMarket only refreshes market data and the kernel's bar cache. It has
// no account adapter, ledger or pilot and cannot run a trading tick.
func SyncMarket(ctx context.Context, feed publicFeed, offline bool, reload func(context.Context) error) (int, error) {
	if err := ctx.Err(); err != nil {
		return 0, err
	}
	var bars int
	if offline {
		if err := feed.BootstrapFromDisk(); err != nil {
			return 0, fmt.Errorf("load market cache: %w", err)
		}
	} else {
		syncCtx, cancel := context.WithTimeout(ctx, 15*time.Second)
		var wg sync.WaitGroup
		var candlesErr, quotesErr, intelErr error
		wg.Add(3)
		go func() {
			defer wg.Done()
			bars, candlesErr = feed.SyncIncrementalCandles(syncCtx)
		}()
		go func() {
			defer wg.Done()
			quotesErr = feed.SyncTickersAndBooks(syncCtx, contracts.ActiveSwaps24)
		}()
		go func() {
			defer wg.Done()
			intelErr = feed.SyncIntel(syncCtx)
		}()
		wg.Wait()
		err := errors.Join(candlesErr, quotesErr, intelErr, syncCtx.Err())
		cancel()
		if err != nil {
			return bars, fmt.Errorf("market sync incomplete: %w", err)
		}
		if bars == 0 {
			return 0, errors.New("market sync returned no confirmed candle series")
		}
	}

	if reload != nil {
		reloadCtx, cancel := context.WithTimeout(ctx, 3*time.Second)
		defer cancel()
		if err := reload(reloadCtx); err != nil {
			return bars, fmt.Errorf("reload bars: %w", err)
		}
	}
	return bars, nil
}
