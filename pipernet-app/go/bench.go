package main

// Compression benchmark and Weissman score.
//
//	W = alpha * (r / r_ref) * (log T_ref / log T)
//
// r is the compression ratio and T the time to compress; the reference codec
// is zlib level 6.  Times are in microseconds so the logarithms stay
// positive.  A score above 1.0 beats the reference.
//
// Go's standard library ships zlib and LZW but no bz2 or lzma compressor, so
// the comparison set differs from the Python version.

import (
	"bytes"
	"compress/lzw"
	"compress/zlib"
	"embed"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"math/rand"
	"sort"
	"strings"
	"time"
)

const (
	benchLimit = 256 * 1024
	reference  = "zlib"
)

type codec struct {
	name   string
	pack   func([]byte) []byte
	unpack func([]byte) ([]byte, error)
}

func zlibAt(level int) func([]byte) []byte {
	return func(d []byte) []byte {
		var buf bytes.Buffer
		w, _ := zlib.NewWriterLevel(&buf, level)
		w.Write(d)
		w.Close()
		return buf.Bytes()
	}
}

func unzlib(d []byte) ([]byte, error) {
	r, err := zlib.NewReader(bytes.NewReader(d))
	if err != nil {
		return nil, err
	}
	return io.ReadAll(r)
}

var codecs = []codec{
	{"middle-out", Compress, Decompress},
	{"zlib", zlibAt(6), unzlib},
	{"zlib-best", zlibAt(9), unzlib},
	{"lzw", func(d []byte) []byte {
		var buf bytes.Buffer
		w := lzw.NewWriter(&buf, lzw.LSB, 8)
		w.Write(d)
		w.Close()
		return buf.Bytes()
	}, func(d []byte) ([]byte, error) { return io.ReadAll(lzw.NewReader(bytes.NewReader(d), lzw.LSB, 8)) }},
}

type BenchRow struct {
	Codec       string  `json:"codec"`
	Size        int     `json:"size"`
	Ratio       float64 `json:"ratio"`
	CompressS   float64 `json:"compress_s"`
	DecompressS float64 `json:"decompress_s"`
	OK          bool    `json:"ok"`
	Weissman    float64 `json:"weissman"`
}

func weissman(ratio, secs, refRatio, refSecs float64) float64 {
	t := math.Max(secs*1e6, 2)
	tRef := math.Max(refSecs*1e6, 2)
	return ratio / refRatio * (math.Log(tRef) / math.Log(t))
}

func runBench(data []byte) []BenchRow {
	rows := make([]BenchRow, 0, len(codecs))
	var ref BenchRow
	for _, c := range codecs {
		t0 := time.Now()
		packed := c.pack(data)
		t1 := time.Now()
		back, err := c.unpack(packed)
		t2 := time.Now()
		row := BenchRow{
			Codec: c.name, Size: len(packed), Ratio: float64(len(data)) / math.Max(float64(len(packed)), 1),
			CompressS: t1.Sub(t0).Seconds(), DecompressS: t2.Sub(t1).Seconds(), OK: err == nil && bytes.Equal(back, data),
		}
		if c.name == reference {
			ref = row
		}
		rows = append(rows, row)
	}
	for i := range rows {
		rows[i].Weissman = weissman(rows[i].Ratio, rows[i].CompressS, ref.Ratio, ref.CompressS)
	}
	return rows
}

// ---------------------------------------------------------------- samples

//go:embed *.go
var ownSource embed.FS

var words = strings.Fields("the network is the computer and every device a node data moves from peer to peer " +
	"without a centre compress encrypt scatter and reassemble storage is shared trust is " +
	"math latency is the enemy middle out beats top down and bottom up a new internet " +
	"decentralised resilient private owned by the people who use it")

type sampleDef struct {
	id, label string
	make      func(rng *rand.Rand, n int) []byte
}

var samples = []sampleDef{
	{"text", "English-like prose", func(rng *rand.Rand, n int) []byte {
		var b strings.Builder
		for b.Len() < n {
			k := 6 + rng.Intn(9)
			line := make([]string, k)
			for i := range line {
				line[i] = words[rng.Intn(len(words))]
			}
			s := strings.Join(line, " ")
			b.WriteString(strings.ToUpper(s[:1]) + s[1:] + ". ")
		}
		return []byte(b.String())[:n]
	}},
	{"logs", "JSON log lines", func(rng *rand.Rand, n int) []byte {
		var b bytes.Buffer
		ts := 1_700_000_000
		rpcs := []string{"find_node", "store", "find_value", "ping"}
		for b.Len() < n {
			ts += rng.Intn(4)
			line, _ := json.Marshal(map[string]any{
				"ts": ts, "node": fmt.Sprintf("fridge-%02d", 1+rng.Intn(12)),
				"rpc": rpcs[rng.Intn(4)], "ms": 18 + rng.Intn(123), "ok": rng.Float64() > 0.04,
			})
			b.Write(line)
			b.WriteByte('\n')
		}
		return b.Bytes()[:n]
	}},
	{"source", "PiperNet's own source code", func(_ *rand.Rand, n int) []byte {
		entries, _ := ownSource.ReadDir(".")
		names := []string{}
		for _, e := range entries {
			names = append(names, e.Name())
		}
		sort.Strings(names)
		var b []byte
		for _, name := range names {
			src, _ := ownSource.ReadFile(name)
			b = append(b, src...)
		}
		return b[:min(n, len(b))]
	}},
	{"dna", "Sequence with reverse repeats", func(rng *rand.Rand, n int) []byte {
		var out []byte
		for len(out) < n {
			seg := make([]byte, 40+rng.Intn(361))
			for i := range seg {
				seg[i] = "ACGT"[rng.Intn(4)]
			}
			out = append(out, seg...)
			if rng.Float64() < 0.6 {
				out = append(out, reversed(seg)...)
			}
		}
		return out[:n]
	}},
	{"random", "Random bytes (incompressible)", func(rng *rand.Rand, n int) []byte {
		out := make([]byte, n)
		rng.Read(out)
		return out
	}},
}

func sample(id string, size int) ([]byte, string, bool) {
	for _, s := range samples {
		if s.id == id {
			return s.make(rand.New(rand.NewSource(1234)), size), s.label, true
		}
	}
	return nil, "", false
}

func formatBench(rows []BenchRow, original int) string {
	var b strings.Builder
	fmt.Fprintf(&b, "%-12s%10s%8s%10s%11s%10s\n", "codec", "bytes", "ratio", "comp ms", "decomp ms", "Weissman")
	for _, r := range rows {
		fmt.Fprintf(&b, "%-12s%10d%8.2f%10.1f%11.1f%10.3f\n", r.Codec, r.Size, r.Ratio, r.CompressS*1e3, r.DecompressS*1e3, r.Weissman)
	}
	fmt.Fprintf(&b, "original: %d bytes; reference codec: %s", original, reference)
	return b.String()
}
