package main

// Middle-out compression: the Go twin of pipernet/middleout.py.
//
//  1. Each block is cut at its midpoint.  The right half is read forwards and
//     the left half backwards, so the encoder works from the middle out.
//  2. LZ77 finds repeats.  A match may be "mirrored": copy N bytes walking
//     backwards.  That lets the backwards-read half reuse the forwards half.
//  3. Canonical Huffman codes shrink the literal/length and distance symbols.
//
// The byte format is identical to the Python and Rust versions, so a file
// compressed by one can be decompressed by the others.

import (
	"container/heap"
	"encoding/binary"
	"errors"
	"sort"
)

const (
	moMagic    = "MO1"
	moBlock    = 1 << 18 // 256 KiB; also the longest match distance
	minMatch   = 3
	maxMatch   = 258
	eob        = 256                             // end-of-block symbol
	nLit       = 257 + (maxMatch - minMatch + 1) // literals, EOB, match lengths
	nDist      = 19                              // distance buckets; +nDist marks a mirrored match
	maxBits    = 15
	modeStored = 0
	modePacked = 1
	matchDepth = 8 // match candidates tried per position
)

// ErrCorrupt is returned when compressed data cannot be decoded.
var ErrCorrupt = errors.New("corrupt middle-out data")

// ---------------------------------------------------------------- bit I/O

type bitWriter struct {
	out []byte
	acc uint64
	n   uint
}

func (w *bitWriter) put(value uint32, bits uint) {
	w.acc = w.acc<<bits | uint64(value)
	w.n += bits
	for w.n >= 8 {
		w.n -= 8
		w.out = append(w.out, byte(w.acc>>w.n))
	}
}

func (w *bitWriter) finish() []byte {
	if w.n > 0 {
		w.out = append(w.out, byte(w.acc<<(8-w.n)))
		w.n = 0
	}
	return w.out
}

type bitReader struct {
	src []byte
	pos int
	acc uint64
	nb  uint
}

// fill makes sure at least k bits are buffered.  Reading past the end yields
// zeros; overrun() reports it so the caller can reject the data.
func (r *bitReader) fill(k uint) {
	for r.nb < k {
		var b byte
		if r.pos < len(r.src) {
			b = r.src[r.pos]
		}
		r.pos++
		r.acc = r.acc<<8 | uint64(b)
		r.nb += 8
	}
}

func (r *bitReader) bits(k uint) uint32 {
	if k == 0 {
		return 0
	}
	r.fill(k)
	r.nb -= k
	v := r.acc >> r.nb
	r.acc &= 1<<r.nb - 1
	return uint32(v)
}

func (r *bitReader) overrun() bool { return r.pos > len(r.src)+4 }

// ---------------------------------------------------------------- Huffman

type huffNode struct {
	weight int
	tie    int // smallest symbol in the subtree; makes ordering deterministic
	syms   []int
}

type huffHeap []huffNode

func (h huffHeap) Len() int { return len(h) }
func (h huffHeap) Less(i, j int) bool {
	if h[i].weight != h[j].weight {
		return h[i].weight < h[j].weight
	}
	return h[i].tie < h[j].tie
}
func (h huffHeap) Swap(i, j int) { h[i], h[j] = h[j], h[i] }
func (h *huffHeap) Push(x any)   { *h = append(*h, x.(huffNode)) }
func (h *huffHeap) Pop() any {
	old := *h
	x := old[len(old)-1]
	*h = old[:len(old)-1]
	return x
}

// codeLengths builds Huffman code lengths, limited to maxBits.
func codeLengths(freq []int) []uint8 {
	lengths := make([]uint8, len(freq))
	type live struct{ f, s int }
	var syms []live
	for s, f := range freq {
		if f > 0 {
			syms = append(syms, live{f, s})
		}
	}
	if len(syms) == 0 {
		return lengths
	}
	if len(syms) == 1 {
		lengths[syms[0].s] = 1
		return lengths
	}
	for {
		depth := make(map[int]uint8, len(syms))
		h := make(huffHeap, 0, len(syms))
		for _, x := range syms {
			h = append(h, huffNode{x.f, x.s, []int{x.s}})
		}
		heap.Init(&h)
		for h.Len() > 1 {
			a := heap.Pop(&h).(huffNode)
			b := heap.Pop(&h).(huffNode)
			for _, s := range a.syms {
				depth[s]++
			}
			for _, s := range b.syms {
				depth[s]++
			}
			heap.Push(&h, huffNode{a.weight + b.weight, min(a.tie, b.tie), append(a.syms, b.syms...)})
		}
		deepest := uint8(0)
		for _, d := range depth {
			deepest = max(deepest, d)
		}
		if deepest <= maxBits {
			for s, d := range depth {
				lengths[s] = d
			}
			return lengths
		}
		for i := range syms { // tree too deep: flatten the frequencies and retry
			syms[i].f = (syms[i].f + 1) / 2
		}
	}
}

// canonical assigns codes in (length, symbol) order, so the decoder can
// rebuild them from the lengths alone.
func canonical(lengths []uint8) []uint32 {
	order := make([]int, 0, len(lengths))
	for s, l := range lengths {
		if l > 0 {
			order = append(order, s)
		}
	}
	sort.Slice(order, func(i, j int) bool {
		a, b := order[i], order[j]
		if lengths[a] != lengths[b] {
			return lengths[a] < lengths[b]
		}
		return a < b
	})
	codes := make([]uint32, len(lengths))
	var code uint32
	var prev uint8
	for _, s := range order {
		code <<= lengths[s] - prev
		codes[s] = code
		code++
		prev = lengths[s]
	}
	return codes
}

// decodeTable is a flat lookup indexed by the next maxBits bits.
// Each entry is symbol<<4 | length; zero means "no such code".
func decodeTable(lengths []uint8) ([]uint16, error) {
	table := make([]uint16, 1<<maxBits)
	codes := canonical(lengths)
	for s, l := range lengths {
		if l == 0 {
			continue
		}
		span := 1 << (maxBits - l)
		start := int(codes[s]) << (maxBits - l)
		if start+span > len(table) {
			return nil, ErrCorrupt
		}
		entry := uint16(s)<<4 | uint16(l)
		for i := start; i < start+span; i++ {
			table[i] = entry
		}
	}
	return table, nil
}

// writeLengths stores code lengths as nibbles; a zero nibble starts a run of
// zeros whose length-1 follows in the next nibble.
func writeLengths(w *bitWriter, lengths []uint8) {
	for i := 0; i < len(lengths); {
		if lengths[i] != 0 {
			w.put(uint32(lengths[i]), 4)
			i++
			continue
		}
		run := 1
		for run < 16 && i+run < len(lengths) && lengths[i+run] == 0 {
			run++
		}
		w.put(0, 4)
		w.put(uint32(run-1), 4)
		i += run
	}
}

func readLengths(r *bitReader, count int) ([]uint8, error) {
	out := make([]uint8, 0, count)
	for len(out) < count {
		if r.overrun() {
			return nil, ErrCorrupt
		}
		if v := r.bits(4); v != 0 {
			out = append(out, uint8(v))
		} else {
			out = append(out, make([]uint8, r.bits(4)+1)...)
		}
	}
	if len(out) != count {
		return nil, ErrCorrupt
	}
	return out, nil
}

// --------------------------------------------------------------- matching

type match struct {
	dist     int
	mirrored bool
}

// chain is a hash chain: head[key] is the latest position with that 3-byte
// key, and prev[pos] links back to the one before it.
type chain struct {
	head map[uint32]int32
	prev []int32
}

func newChain(n int) chain { return chain{map[uint32]int32{}, make([]int32, n)} }

func (c *chain) add(key uint32, pos int) {
	if old, ok := c.head[key]; ok {
		c.prev[pos] = old
	} else {
		c.prev[pos] = -1
	}
	c.head[key] = int32(pos)
}

func (c *chain) first(key uint32) int32 {
	if p, ok := c.head[key]; ok {
		return p
	}
	return -1
}

// tokenize is a greedy LZ77 pass over t with forward and mirrored candidates.
// syms holds literals (0-255), match lengths (254+length) and a final EOB.
func tokenize(t []byte) (syms []uint16, matches []match) {
	n := len(t)
	fwd, mir := newChain(n), newChain(n)
	last := n - minMatch
	for i := 0; i < n; {
		best, bestDist, bestMir := 0, 0, false
		if i <= last {
			key := uint32(t[i])<<16 | uint32(t[i+1])<<8 | uint32(t[i+2])
			room := min(maxMatch, n-i)
			for j, tries := fwd.first(key), 0; j >= 0 && tries < matchDepth; j, tries = fwd.prev[j], tries+1 {
				l := 3
				for l < room && t[int(j)+l] == t[i+l] {
					l++
				}
				if l > best {
					best, bestDist, bestMir = l, i-int(j), false
					if l == room {
						break
					}
				}
			}
			if best < room {
				for j, tries := mir.first(key), 0; j >= 0 && tries < matchDepth; j, tries = mir.prev[j], tries+1 {
					lim := min(room, int(j)+1)
					l := 3
					for l < lim && t[int(j)-l] == t[i+l] {
						l++
					}
					if l > best {
						best, bestDist, bestMir = l, i-int(j), true
						if l == room {
							break
						}
					}
				}
			}
		}
		end := i + 1
		if best >= minMatch {
			syms = append(syms, uint16(254+best))
			matches = append(matches, match{bestDist, bestMir})
			end = i + best
		} else {
			syms = append(syms, uint16(t[i]))
		}
		for ; i < end; i++ { // index every position we step over
			if i <= last {
				fwd.add(uint32(t[i])<<16|uint32(t[i+1])<<8|uint32(t[i+2]), i)
			}
			if i >= 2 {
				mir.add(uint32(t[i])<<16|uint32(t[i-1])<<8|uint32(t[i-2]), i)
			}
		}
	}
	return append(syms, eob), matches
}

func reversed(b []byte) []byte {
	out := make([]byte, len(b))
	for i, v := range b {
		out[len(b)-1-i] = v
	}
	return out
}

func packBlock(data []byte) []byte {
	mid := len(data) / 2
	t := append(append([]byte{}, data[mid:]...), reversed(data[:mid])...) // middle->end, then middle->start
	syms, matches := tokenize(t)

	type distTok struct {
		sym   int
		extra uint32
		ebits uint
	}
	lfreq := make([]int, nLit)
	for _, s := range syms {
		lfreq[s]++
	}
	dfreq := make([]int, 2*nDist)
	dtok := make([]distTok, len(matches))
	for i, m := range matches {
		d := uint32(m.dist - 1)
		c := bitLen(d)
		tok := distTok{sym: c}
		if c > 1 {
			tok.extra, tok.ebits = d-1<<(c-1), uint(c-1)
		}
		if m.mirrored {
			tok.sym += nDist
		}
		dtok[i] = tok
		dfreq[tok.sym]++
	}

	llen, dlen := codeLengths(lfreq), codeLengths(dfreq)
	lcode, dcode := canonical(llen), canonical(dlen)
	w := &bitWriter{}
	writeLengths(w, llen)
	writeLengths(w, dlen)
	di := 0
	for _, s := range syms {
		w.put(lcode[s], uint(llen[s]))
		if s > eob {
			tok := dtok[di]
			di++
			w.put(dcode[tok.sym], uint(dlen[tok.sym]))
			if tok.ebits > 0 {
				w.put(tok.extra, tok.ebits)
			}
		}
	}
	return w.finish()
}

func bitLen(v uint32) int {
	n := 0
	for ; v > 0; v >>= 1 {
		n++
	}
	return n
}

func unpackBlock(buf []byte, n int) ([]byte, error) {
	r := &bitReader{src: buf}
	ll, err := readLengths(r, nLit)
	if err != nil {
		return nil, err
	}
	dl, err := readLengths(r, 2*nDist)
	if err != nil {
		return nil, err
	}
	ltab, err := decodeTable(ll)
	if err != nil {
		return nil, err
	}
	dtab, err := decodeTable(dl)
	if err != nil {
		return nil, err
	}
	out := make([]byte, 0, n)
	for {
		if r.overrun() || len(out) > n {
			return nil, ErrCorrupt
		}
		r.fill(maxBits)
		e := ltab[(r.acc>>(r.nb-maxBits))&0x7FFF]
		if e == 0 {
			return nil, ErrCorrupt
		}
		r.nb -= uint(e & 15)
		r.acc &= 1<<r.nb - 1
		sym := int(e >> 4)
		if sym < 256 {
			out = append(out, byte(sym))
			continue
		}
		if sym == eob {
			break
		}
		length := sym - 254
		r.fill(maxBits)
		e = dtab[(r.acc>>(r.nb-maxBits))&0x7FFF]
		if e == 0 {
			return nil, ErrCorrupt
		}
		r.nb -= uint(e & 15)
		r.acc &= 1<<r.nb - 1
		c := int(e >> 4)
		mirrored := c >= nDist
		if mirrored {
			c -= nDist
		}
		d := c
		if c > 1 {
			d = 1<<(c-1) + int(r.bits(uint(c-1)))
		}
		j := len(out) - d - 1
		if j < 0 {
			return nil, ErrCorrupt
		}
		if mirrored {
			if j-length+1 < 0 {
				return nil, ErrCorrupt
			}
			for k := 0; k < length; k++ {
				out = append(out, out[j-k])
			}
		} else {
			for k := 0; k < length; k++ { // byte by byte, so overlapping copies work
				out = append(out, out[j+k])
			}
		}
	}
	if len(out) != n {
		return nil, ErrCorrupt
	}
	right := n - n/2
	return append(reversed(out[right:]), out[:right]...), nil // undo the middle-out split
}

// ------------------------------------------------------------- public API

// Compress returns the middle-out encoding of data.
func Compress(data []byte) []byte {
	out := []byte(moMagic)
	for off := 0; off < len(data); off += moBlock {
		raw := data[off:min(off+moBlock, len(data))]
		mode, body := byte(modeStored), raw
		if len(raw) >= 16 {
			if packed := packBlock(raw); len(packed) < len(raw) {
				mode, body = modePacked, packed
			}
		}
		out = append(out, mode)
		out = binary.BigEndian.AppendUint32(out, uint32(len(raw)))
		out = binary.BigEndian.AppendUint32(out, uint32(len(body)))
		out = append(out, body...)
	}
	return out
}

// Decompress reverses Compress.
func Decompress(blob []byte) ([]byte, error) {
	if len(blob) < 3 || string(blob[:3]) != moMagic {
		return nil, ErrCorrupt
	}
	var out []byte
	for pos := 3; pos < len(blob); {
		if pos+9 > len(blob) {
			return nil, ErrCorrupt
		}
		mode := blob[pos]
		n := int(binary.BigEndian.Uint32(blob[pos+1:]))
		m := int(binary.BigEndian.Uint32(blob[pos+5:]))
		pos += 9
		if m > len(blob)-pos || n > moBlock {
			return nil, ErrCorrupt
		}
		body := blob[pos : pos+m]
		pos += m
		switch {
		case mode == modeStored && n == m:
			out = append(out, body...)
		case mode == modePacked:
			raw, err := unpackBlock(body, n)
			if err != nil {
				return nil, err
			}
			out = append(out, raw...)
		default:
			return nil, ErrCorrupt
		}
	}
	if out == nil {
		out = []byte{}
	}
	return out, nil
}
