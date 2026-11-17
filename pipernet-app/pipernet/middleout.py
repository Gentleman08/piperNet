"""Middle-out compression.

A small, real, lossless codec written in pure Python.

How it works
------------
1. *Middle-out transform.*  Each block is cut at its midpoint.  The right half
   is read forwards (middle -> end) and the left half is read backwards
   (middle -> start), so the encoder literally works from the middle out.
2. *LZ77 with mirrored matches.*  Besides ordinary back-references, a match may
   be *mirrored*: "copy N bytes starting at distance D, walking backwards".
   That lets the backwards-read left half reuse data from the forwards-read
   right half (and catches palindromic structure for free).
3. *Canonical Huffman coding* of literals/lengths and of distances.

It is a toy next to zlib (pure Python is slow, and matching is greedy), but it
round-trips any input and the benchmark reports an honest Weissman score.
"""

from __future__ import annotations

import heapq
import struct

MAGIC = b"MO1"
BLOCK = 1 << 18  # 256 KiB; also the maximum match distance
MIN_MATCH = 3
MAX_MATCH = 258
EOB = 256
NLIT = 257 + (MAX_MATCH - MIN_MATCH + 1)  # literals, end-of-block, lengths
NDIST = 19  # distance buckets; +NDIST marks a mirrored match
MAXBITS = 15
STORED, PACKED = 0, 1


class CorruptData(ValueError):
    pass


# ---------------------------------------------------------------- bit output


class _BitWriter:
    def __init__(self) -> None:
        self.out = bytearray()
        self.acc = 0
        self.n = 0

    def put(self, value: int, bits: int) -> None:
        self.acc = (self.acc << bits) | value
        self.n += bits
        if self.n >= 2048:
            extra = self.n & 7
            self.out += (self.acc >> extra).to_bytes(self.n >> 3, "big")
            self.acc &= (1 << extra) - 1
            self.n = extra

    def finish(self) -> bytes:
        pad = -self.n & 7
        self.acc <<= pad
        self.n += pad
        self.out += self.acc.to_bytes(self.n >> 3, "big")
        self.acc = self.n = 0
        return bytes(self.out)


# ------------------------------------------------------------------- Huffman


def _code_lengths(freq: list[int]) -> list[int]:
    """Huffman code lengths, limited to MAXBITS."""
    lengths = [0] * len(freq)
    live = [(f, s) for s, f in enumerate(freq) if f]
    if not live:
        return lengths
    if len(live) == 1:
        lengths[live[0][1]] = 1
        return lengths
    while True:
        depth = {s: 0 for _, s in live}
        heap = [(f, s, [s]) for f, s in live]
        heapq.heapify(heap)
        while len(heap) > 1:
            fa, ta, sa = heapq.heappop(heap)
            fb, tb, sb = heapq.heappop(heap)
            for s in sa:
                depth[s] += 1
            for s in sb:
                depth[s] += 1
            heapq.heappush(heap, (fa + fb, min(ta, tb), sa + sb))
        if max(depth.values()) <= MAXBITS:
            break
        live = [((f + 1) // 2, s) for f, s in live]  # flatten and retry
    for s, d in depth.items():
        lengths[s] = d
    return lengths


def _canonical(lengths: list[int]) -> list[int]:
    codes = [0] * len(lengths)
    code = 0
    prev = 0
    for length, sym in sorted((l, s) for s, l in enumerate(lengths) if l):
        code <<= length - prev
        codes[sym] = code
        code += 1
        prev = length
    return codes


def _decode_table(lengths: list[int]) -> list[int]:
    """Flat lookup indexed by the next MAXBITS bits -> (symbol << 4) | length."""
    table = [0] * (1 << MAXBITS)
    codes = _canonical(lengths)
    for sym, length in enumerate(lengths):
        if length:
            span = 1 << (MAXBITS - length)
            start = codes[sym] << (MAXBITS - length)
            if start + span > len(table):
                raise CorruptData("over-subscribed Huffman code")
            table[start : start + span] = [(sym << 4) | length] * span
    return table


def _write_lengths(w: _BitWriter, lengths: list[int]) -> None:
    i, n = 0, len(lengths)
    while i < n:
        if lengths[i]:
            w.put(lengths[i], 4)
            i += 1
        else:
            run = 1
            while run < 16 and i + run < n and not lengths[i + run]:
                run += 1
            w.put(0, 4)
            w.put(run - 1, 4)
            i += run


# ------------------------------------------------------------------ matching


def _tokenize(t: bytes, depth: int):
    """Greedy LZ77 over `t`, with forward and mirrored match candidates."""
    n = len(t)
    syms: list[int] = []
    dists: list[tuple[int, int]] = []  # (distance, mirrored)
    fwd: dict[bytes, list[int]] = {}
    mir: dict[bytes, list[int]] = {}
    i = 0
    last = n - MIN_MATCH
    while i < n:
        best = 0
        bdist = bmir = 0
        if i <= last:
            key = t[i : i + 3]
            room = min(MAX_MATCH, n - i)
            cands = fwd.get(key)
            if cands:
                for j in cands[: -depth - 1 : -1]:
                    l = 3
                    while l < room and t[j + l] == t[i + l]:
                        l += 1
                    if l > best:
                        best, bdist, bmir = l, i - j, 0
                        if l == room:
                            break
            cands = mir.get(key)
            if cands and best < room:
                for j in cands[: -depth - 1 : -1]:
                    lim = min(room, j + 1)
                    l = 3
                    while l < lim and t[j - l] == t[i + l]:
                        l += 1
                    if l > best:
                        best, bdist, bmir = l, i - j, 1
                        if l == room:
                            break
        if best >= MIN_MATCH:
            syms.append(254 + best)
            dists.append((bdist, bmir))
            end = i + best
        else:
            syms.append(t[i])
            end = i + 1
        while i < end:  # index every position we step over
            if i <= last:
                k = t[i : i + 3]
                lst = fwd.get(k)
                if lst is None:
                    fwd[k] = [i]
                else:
                    lst.append(i)
            if i >= 2:
                k = t[i - 2 : i + 1][::-1]
                lst = mir.get(k)
                if lst is None:
                    mir[k] = [i]
                else:
                    lst.append(i)
            i += 1
    syms.append(EOB)
    return syms, dists


def _pack_block(data: bytes, depth: int) -> bytes:
    mid = len(data) // 2
    t = data[mid:] + data[:mid][::-1]  # middle -> end, then middle -> start
    syms, dists = _tokenize(t, depth)

    lfreq = [0] * NLIT
    for s in syms:
        lfreq[s] += 1
    dfreq = [0] * (2 * NDIST)
    dtok = []
    for dist, mirrored in dists:
        d = dist - 1
        c = d.bit_length()
        if c <= 1:
            dtok.append((c + NDIST * mirrored, 0, 0))
        else:
            dtok.append((c + NDIST * mirrored, d - (1 << (c - 1)), c - 1))
        dfreq[dtok[-1][0]] += 1

    llen, dlen = _code_lengths(lfreq), _code_lengths(dfreq)
    lcode, dcode = _canonical(llen), _canonical(dlen)
    w = _BitWriter()
    _write_lengths(w, llen)
    _write_lengths(w, dlen)
    put = w.put
    di = 0
    for s in syms:
        put(lcode[s], llen[s])
        if s > EOB:
            ds, extra, ebits = dtok[di]
            di += 1
            put(dcode[ds], dlen[ds])
            if ebits:
                put(extra, ebits)
    return w.finish()


def _unpack_block(buf: bytes, n: int) -> bytes:
    src = buf + b"\0\0\0\0"
    pos = acc = nb = 0

    def bits(k: int) -> int:
        nonlocal pos, acc, nb
        while nb < k:
            acc = (acc << 8) | src[pos]
            pos += 1
            nb += 8
        nb -= k
        v = acc >> nb
        acc &= (1 << nb) - 1
        return v

    def read_lengths(count: int) -> list[int]:
        out: list[int] = []
        while len(out) < count:
            v = bits(4)
            if v:
                out.append(v)
            else:
                out.extend([0] * (bits(4) + 1))
        if len(out) != count:
            raise CorruptData("bad code-length table")
        return out

    try:
        ltab = _decode_table(read_lengths(NLIT))
        dtab = _decode_table(read_lengths(2 * NDIST))
        out = bytearray()
        while True:
            while nb < MAXBITS:
                acc = (acc << 8) | src[pos]
                pos += 1
                nb += 8
            e = ltab[(acc >> (nb - MAXBITS)) & 0x7FFF]
            if not e:
                raise CorruptData("invalid literal/length code")
            nb -= e & 15
            acc &= (1 << nb) - 1
            sym = e >> 4
            if sym < 256:
                out.append(sym)
                continue
            if sym == EOB:
                break
            length = sym - 254
            while nb < MAXBITS:
                acc = (acc << 8) | src[pos]
                pos += 1
                nb += 8
            e = dtab[(acc >> (nb - MAXBITS)) & 0x7FFF]
            if not e:
                raise CorruptData("invalid distance code")
            nb -= e & 15
            acc &= (1 << nb) - 1
            c = e >> 4
            mirrored = c >= NDIST
            if mirrored:
                c -= NDIST
            d = c if c <= 1 else (1 << (c - 1)) + bits(c - 1)
            j = len(out) - d - 1
            if j < 0:
                raise CorruptData("distance before start of block")
            if mirrored:
                lo = j - length + 1
                if lo < 0:
                    raise CorruptData("mirrored match runs off the start")
                out += out[lo : j + 1][::-1]
            elif d + 1 >= length:
                out += out[j : j + length]
            else:  # overlapping copy: repeat the tail pattern
                seg = bytes(out[j:])
                out += (seg * (length // len(seg) + 1))[:length]
            if len(out) > n:
                raise CorruptData("block longer than declared")
    except IndexError:
        raise CorruptData("truncated block") from None
    if len(out) != n:
        raise CorruptData("block shorter than declared")
    right = n - n // 2
    return bytes(out[right:][::-1] + out[:right])  # undo the middle-out split


# ---------------------------------------------------------------- public API


def compress(data: bytes, depth: int = 8) -> bytes:
    """Compress `data`. `depth` = match candidates tried per position."""
    data = bytes(data)
    out = [MAGIC]
    for off in range(0, len(data), BLOCK):
        raw = data[off : off + BLOCK]
        packed = _pack_block(raw, depth) if len(raw) >= 16 else raw
        if len(packed) < len(raw):
            out.append(struct.pack(">BII", PACKED, len(raw), len(packed)))
            out.append(packed)
        else:  # incompressible: store as-is
            out.append(struct.pack(">BII", STORED, len(raw), len(raw)))
            out.append(raw)
    return b"".join(out)


def decompress(blob: bytes) -> bytes:
    blob = bytes(blob)
    if blob[:3] != MAGIC:
        raise CorruptData("not a middle-out stream")
    out = []
    pos = 3
    while pos < len(blob):
        if pos + 9 > len(blob):
            raise CorruptData("truncated block header")
        mode, n, m = struct.unpack_from(">BII", blob, pos)
        pos += 9
        body = blob[pos : pos + m]
        pos += m
        if len(body) != m or n > BLOCK:
            raise CorruptData("truncated or oversized block")
        if mode == STORED:
            if n != m:
                raise CorruptData("bad stored block")
            out.append(body)
        elif mode == PACKED:
            out.append(_unpack_block(body, n))
        else:
            raise CorruptData("unknown block mode")
    return b"".join(out)
