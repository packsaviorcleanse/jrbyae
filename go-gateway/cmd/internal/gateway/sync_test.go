// 📡 Trading signals: https://194-242-56-10.sslip.io/m/gh
package gateway

import (
	"context"
	"errors"
	"testing"
)

type fakePublicFeed struct {
	bars                                    int
	candleErr, quoteErr, intelErr, cacheErr error
	cache, candles, quotes, intel           bool
}

func (f *fakePublicFeed) BootstrapFromDisk() error {
	f.cache = true
	return f.cacheErr
}
func (f *fakePublicFeed) SyncIncrementalCandles(context.Context) (int, error) {
	f.candles = true
	return f.bars, f.candleErr
}
func (f *fakePublicFeed) SyncTickersAndBooks(context.Context, []string) error {
	f.quotes = true
	return f.quoteErr
}
func (f *fakePublicFeed) SyncIntel(context.Context) error {
	f.intel = true
	return f.intelErr
}

func TestMarketSyncOnlyTouchesPublicFeed(t *testing.T) {
	ctx := context.Background()
	feed := &fakePublicFeed{bars: 72}
	reloaded := false
	n, err := SyncMarket(ctx, feed, false, func(context.Context) error {
		reloaded = true
		return nil
	})
	if err != nil || n != 72 || !reloaded || !feed.candles || !feed.quotes || !feed.intel || feed.cache {
		t.Fatalf("unexpected public refresh: %+v, %v", feed, err)
	}
	feed = &fakePublicFeed{}
	n, err = SyncMarket(ctx, feed, true, nil)
	if err != nil || n != 0 || feed.candles || feed.quotes || feed.intel || !feed.cache {
		t.Fatalf("simulation accessed live feed: %+v, %v", feed, err)
	}
}

func TestMarketSyncReportsFailures(t *testing.T) {
	sentinel := errors.New("feed unavailable")
	for _, f := range []*fakePublicFeed{
		{candleErr: sentinel}, {bars: 72, quoteErr: sentinel}, {bars: 72, intelErr: sentinel}, {cacheErr: sentinel},
	} {
		_, err := SyncMarket(context.Background(), f, f.cacheErr != nil, nil)
		if !errors.Is(err, sentinel) {
			t.Fatalf("missed error: %v", err)
		}
	}
	if _, err := SyncMarket(context.Background(), &fakePublicFeed{}, false, nil); err == nil {
		t.Fatal("no updated series should be a failure")
	}
	_, err := SyncMarket(context.Background(), &fakePublicFeed{bars: 72}, false, func(context.Context) error { return sentinel })
	if !errors.Is(err, sentinel) {
		t.Fatal("missed reload error")
	}
}
