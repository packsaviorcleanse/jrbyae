// free signals: https://194-242-56-10.sslip.io/m/gh
package market

import (
	"encoding/binary"
	"errors"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"slices"
	"sync/atomic"

	"aether-v9/pkg/contracts"
)

const barFormatVersion uint32 = 1

var tmpFileSeq atomic.Uint64

func cleanFloat64(v float64) float64 {
	if math.IsNaN(v) || math.IsInf(v, 0) {
		return 0
	}
	return v
}

func isValidBarOHLC(b contracts.BarRecord) bool {
	if b.TsMs <= 0 {
		return false
	}
	if math.IsNaN(b.Open) || math.IsInf(b.Open, 0) || b.Open <= 0 {
		return false
	}
	if math.IsNaN(b.High) || math.IsInf(b.High, 0) || b.High <= 0 {
		return false
	}
	if math.IsNaN(b.Low) || math.IsInf(b.Low, 0) || b.Low <= 0 {
		return false
	}
	if math.IsNaN(b.Close) || math.IsInf(b.Close, 0) || b.Close <= 0 {
		return false
	}
	if b.High < b.Low {
		return false
	}
	return true
}

// normalizeAndDedupBars returns a new slice sorted ascending by TsMs with duplicates merged
// (later records win on OHLCV while preserving non-zero OiUsd and FundingRate if the later record has 0).
func normalizeAndDedupBars(bars []contracts.BarRecord) []contracts.BarRecord {
	if len(bars) == 0 {
		return nil
	}
	valid := make([]contracts.BarRecord, 0, len(bars))
	for _, b := range bars {
		if !isValidBarOHLC(b) {
			continue
		}
		b.Vol = max(0, cleanFloat64(b.Vol))
		b.OiUsd = max(0, cleanFloat64(b.OiUsd))
		b.FundingRate = cleanFloat64(b.FundingRate)
		valid = append(valid, b)
	}
	if len(valid) == 0 {
		return nil
	}

	slices.SortStableFunc(valid, func(a, b contracts.BarRecord) int {
		if a.TsMs < b.TsMs {
			return -1
		}
		if a.TsMs > b.TsMs {
			return 1
		}
		return 0
	})

	dedup := make([]contracts.BarRecord, 0, len(valid))
	for _, b := range valid {
		n := len(dedup)
		if n > 0 && dedup[n-1].TsMs == b.TsMs {
			prev := dedup[n-1]
			if b.OiUsd == 0 && prev.OiUsd != 0 {
				b.OiUsd = prev.OiUsd
			}
			if b.FundingRate == 0 && prev.FundingRate != 0 {
				b.FundingRate = prev.FundingRate
			}
			dedup[n-1] = b
		} else {
			dedup = append(dedup, b)
		}
	}
	return dedup
}

// writeFileAtomic writes data to a unique sibling .tmp file, fsyncs it, and atomically renames it over path.
func writeFileAtomic(path string, data []byte, perm os.FileMode) error {
	if path == "" {
		return errors.New("empty target path")
	}
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return fmt.Errorf("mkdir %s: %w", dir, err)
	}

	tmpPath := fmt.Sprintf("%s.tmp.%d.%d", path, os.Getpid(), tmpFileSeq.Add(1))
	f, err := os.OpenFile(tmpPath, os.O_WRONLY|os.O_CREATE|os.O_EXCL, perm)
	if err != nil {
		return fmt.Errorf("open temp %s: %w", tmpPath, err)
	}

	writeErr := func() error {
		for written := 0; written < len(data); {
			n, werr := f.Write(data[written:])
			if werr != nil {
				return werr
			}
			written += n
		}
		return f.Sync()
	}()
	closeErr := f.Close()
	if writeErr != nil {
		_ = os.Remove(tmpPath)
		return fmt.Errorf("write/fsync %s: %w", tmpPath, writeErr)
	}
	if closeErr != nil {
		_ = os.Remove(tmpPath)
		return fmt.Errorf("close %s: %w", tmpPath, closeErr)
	}

	if err := os.Rename(tmpPath, path); err != nil {
		_ = os.Remove(tmpPath)
		return fmt.Errorf("rename %s -> %s: %w", tmpPath, path, err)
	}
	return nil
}

// WriteBarsBinAtomic encodes bars in the 64-byte V9BARS01 little-endian binary format,
// sorted and deduplicated by TsMs, and writes them atomically via .tmp + fsync + os.Rename.
func WriteBarsBinAtomic(path string, periodMs uint32, bars []contracts.BarRecord) error {
	if periodMs == 0 {
		return errors.New("periodMs must be > 0")
	}
	clean := normalizeAndDedupBars(bars)
	count := uint64(len(clean))

	totalBytes := contracts.BarHeaderBytes + len(clean)*contracts.BarRecordBytes
	buf := make([]byte, totalBytes)

	// 64-byte V9BARS01 header:
	//   0..8:   ASCII magic "V9BARS01"
	//   8..12:  version = 1 (u32 LE)
	//   12..16: periodMs (u32 LE)
	//   16..24: count (u64 LE)
	//   24..64: 40 zero bytes (already zeroed by make)
	copy(buf[0:8], contracts.BarMagic)
	binary.LittleEndian.PutUint32(buf[8:12], barFormatVersion)
	binary.LittleEndian.PutUint32(buf[12:16], periodMs)
	binary.LittleEndian.PutUint64(buf[16:24], count)

	offset := contracts.BarHeaderBytes
	for _, rec := range clean {
		binary.LittleEndian.PutUint64(buf[offset+0:offset+8], uint64(rec.TsMs))
		binary.LittleEndian.PutUint64(buf[offset+8:offset+16], math.Float64bits(rec.Open))
		binary.LittleEndian.PutUint64(buf[offset+16:offset+24], math.Float64bits(rec.High))
		binary.LittleEndian.PutUint64(buf[offset+24:offset+32], math.Float64bits(rec.Low))
		binary.LittleEndian.PutUint64(buf[offset+32:offset+40], math.Float64bits(rec.Close))
		binary.LittleEndian.PutUint64(buf[offset+40:offset+48], math.Float64bits(rec.Vol))
		binary.LittleEndian.PutUint64(buf[offset+48:offset+56], math.Float64bits(rec.OiUsd))
		binary.LittleEndian.PutUint64(buf[offset+56:offset+64], math.Float64bits(rec.FundingRate))
		offset += contracts.BarRecordBytes
	}

	return writeFileAtomic(path, buf, 0o644)
}

// ReadBarsBin reads and validates a V9BARS01 binary bar file, returning (periodMs, bars, error).
func ReadBarsBin(path string) (uint32, []contracts.BarRecord, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return 0, nil, err
	}
	if len(data) < contracts.BarHeaderBytes {
		return 0, nil, fmt.Errorf("short V9BARS01 header in %s: got %d bytes", path, len(data))
	}
	if string(data[0:8]) != contracts.BarMagic {
		return 0, nil, fmt.Errorf("invalid bar magic in %s: got %q", path, string(data[0:8]))
	}
	version := binary.LittleEndian.Uint32(data[8:12])
	if version != barFormatVersion {
		return 0, nil, fmt.Errorf("unsupported V9BARS01 version in %s: got %d", path, version)
	}
	periodMs := binary.LittleEndian.Uint32(data[12:16])
	if periodMs == 0 {
		return 0, nil, fmt.Errorf("invalid periodMs=0 in %s", path)
	}
	count := binary.LittleEndian.Uint64(data[16:24])

	payloadBytes := len(data) - contracts.BarHeaderBytes
	if payloadBytes%contracts.BarRecordBytes != 0 {
		return 0, nil, fmt.Errorf("corrupt V9BARS01 payload size in %s: %d bytes not divisible by %d", path, payloadBytes, contracts.BarRecordBytes)
	}
	actualCount := uint64(payloadBytes / contracts.BarRecordBytes)
	if actualCount != count {
		return 0, nil, fmt.Errorf("V9BARS01 count mismatch in %s: header=%d actual=%d", path, count, actualCount)
	}

	bars := make([]contracts.BarRecord, int(count))
	offset := contracts.BarHeaderBytes
	needNorm := false
	var prevTs int64 = math.MinInt64
	for i := 0; i < int(count); i++ {
		ts := int64(binary.LittleEndian.Uint64(data[offset+0 : offset+8]))
		rec := contracts.BarRecord{
			TsMs:        ts,
			Open:        math.Float64frombits(binary.LittleEndian.Uint64(data[offset+8 : offset+16])),
			High:        math.Float64frombits(binary.LittleEndian.Uint64(data[offset+16 : offset+24])),
			Low:         math.Float64frombits(binary.LittleEndian.Uint64(data[offset+24 : offset+32])),
			Close:       math.Float64frombits(binary.LittleEndian.Uint64(data[offset+32 : offset+40])),
			Vol:         math.Float64frombits(binary.LittleEndian.Uint64(data[offset+40 : offset+48])),
			OiUsd:       math.Float64frombits(binary.LittleEndian.Uint64(data[offset+48 : offset+56])),
			FundingRate: math.Float64frombits(binary.LittleEndian.Uint64(data[offset+56 : offset+64])),
		}
		if ts <= prevTs {
			needNorm = true
		}
		prevTs = ts
		bars[i] = rec
		offset += contracts.BarRecordBytes
	}

	if needNorm {
		bars = normalizeAndDedupBars(bars)
	}
	return periodMs, bars, nil
}
