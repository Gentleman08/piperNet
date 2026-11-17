//! Middle-out compression: the Rust twin of `pipernet/middleout.py`.
//!
//! 1. Each block is cut at its midpoint.  The right half is read forwards and
//!    the left half backwards, so the encoder works from the middle out.
//! 2. LZ77 finds repeats.  A match may be *mirrored*: copy N bytes walking
//!    backwards.  That lets the backwards-read half reuse the forwards half.
//! 3. Canonical Huffman codes shrink the literal/length and distance symbols.
//!
//! The byte format is identical in all three languages.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

const MAGIC: &[u8] = b"MO1";
pub const BLOCK: usize = 1 << 18; // 256 KiB; also the longest match distance
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const EOB: usize = 256; // end-of-block symbol
const NLIT: usize = 257 + (MAX_MATCH - MIN_MATCH + 1); // literals, EOB, match lengths
const NDIST: usize = 19; // distance buckets; +NDIST marks a mirrored match
const MAX_BITS: u32 = 15;
const DEPTH: usize = 8; // match candidates tried per position
const STORED: u8 = 0;
const PACKED: u8 = 1;

/// Returned when compressed data cannot be decoded.
#[derive(Debug, PartialEq)]
pub struct Corrupt;

// ------------------------------------------------------------------ bit I/O

#[derive(Default)]
struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitWriter {
    fn put(&mut self, value: u32, bits: u32) {
        self.acc = (self.acc << bits) | value as u64;
        self.n += bits;
        while self.n >= 8 {
            self.n -= 8;
            self.out.push((self.acc >> self.n) as u8);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.out.push((self.acc << (8 - self.n)) as u8);
        }
        self.out
    }
}

struct BitReader<'a> {
    src: &'a [u8],
    pos: usize,
    acc: u64,
    nb: u32,
}

impl BitReader<'_> {
    /// Buffer at least `k` bits.  Reading past the end yields zeros;
    /// `overrun` reports it so the caller can reject the data.
    fn fill(&mut self, k: u32) {
        while self.nb < k {
            let byte = self.src.get(self.pos).copied().unwrap_or(0);
            self.pos += 1;
            self.acc = (self.acc << 8) | byte as u64;
            self.nb += 8;
        }
    }

    fn bits(&mut self, k: u32) -> u32 {
        if k == 0 {
            return 0;
        }
        self.fill(k);
        self.take(k)
    }

    /// Remove `k` already-buffered bits from the front.
    fn take(&mut self, k: u32) -> u32 {
        self.nb -= k;
        let v = self.acc >> self.nb;
        self.acc &= (1u64 << self.nb) - 1;
        v as u32
    }

    fn peek(&mut self) -> usize {
        self.fill(MAX_BITS);
        ((self.acc >> (self.nb - MAX_BITS)) & 0x7FFF) as usize
    }

    fn overrun(&self) -> bool {
        self.pos > self.src.len() + 4
    }
}

// ------------------------------------------------------------------ Huffman

/// Huffman code lengths, limited to MAX_BITS.
fn code_lengths(freq: &[usize]) -> Vec<u8> {
    let mut live: Vec<(usize, usize)> =
        freq.iter().enumerate().filter(|(_, &f)| f > 0).map(|(s, &f)| (f, s)).collect();
    let mut lengths = vec![0u8; freq.len()];
    if live.len() == 1 {
        lengths[live[0].1] = 1;
    }
    if live.len() < 2 {
        return lengths;
    }
    loop {
        // Min-heap of (weight, tie-break, symbols in this subtree).
        let mut depth = vec![0u32; freq.len()];
        let mut heap: BinaryHeap<Reverse<(usize, usize, Vec<usize>)>> =
            live.iter().map(|&(f, s)| Reverse((f, s, vec![s]))).collect();
        while heap.len() > 1 {
            let Reverse((fa, ta, mut sa)) = heap.pop().unwrap();
            let Reverse((fb, tb, sb)) = heap.pop().unwrap();
            sa.extend(sb);
            for &s in &sa {
                depth[s] += 1;
            }
            heap.push(Reverse((fa + fb, ta.min(tb), sa)));
        }
        if depth.iter().all(|&d| d <= MAX_BITS) {
            return depth.into_iter().map(|d| d as u8).collect();
        }
        for entry in &mut live {
            entry.0 = (entry.0 + 1) / 2; // tree too deep: flatten and retry
        }
    }
}

/// Codes assigned in (length, symbol) order, so the decoder can rebuild them
/// from the lengths alone.
fn canonical(lengths: &[u8]) -> Vec<u32> {
    let mut order: Vec<usize> = (0..lengths.len()).filter(|&s| lengths[s] > 0).collect();
    order.sort_by_key(|&s| (lengths[s], s));
    let mut codes = vec![0u32; lengths.len()];
    let (mut code, mut prev) = (0u32, 0u8);
    for s in order {
        code <<= lengths[s] - prev;
        codes[s] = code;
        code += 1;
        prev = lengths[s];
    }
    codes
}

/// Flat lookup indexed by the next MAX_BITS bits.  Each entry is
/// `symbol << 4 | length`; zero means "no such code".
fn decode_table(lengths: &[u8]) -> Result<Vec<u16>, Corrupt> {
    let mut table = vec![0u16; 1 << MAX_BITS];
    let codes = canonical(lengths);
    for (s, &l) in lengths.iter().enumerate() {
        if l == 0 {
            continue;
        }
        let shift = MAX_BITS - l as u32;
        let start = (codes[s] as usize) << shift;
        let slots = table.get_mut(start..start + (1 << shift)).ok_or(Corrupt)?;
        slots.fill((s as u16) << 4 | l as u16);
    }
    Ok(table)
}

/// Code lengths as nibbles; a zero nibble starts a run of zeros whose
/// length-1 follows in the next nibble.
fn write_lengths(w: &mut BitWriter, lengths: &[u8]) {
    let mut i = 0;
    while i < lengths.len() {
        if lengths[i] != 0 {
            w.put(lengths[i] as u32, 4);
            i += 1;
            continue;
        }
        let mut run = 1;
        while run < 16 && i + run < lengths.len() && lengths[i + run] == 0 {
            run += 1;
        }
        w.put(0, 4);
        w.put(run as u32 - 1, 4);
        i += run;
    }
}

fn read_lengths(r: &mut BitReader, count: usize) -> Result<Vec<u8>, Corrupt> {
    let mut out = Vec::with_capacity(count);
    while out.len() < count {
        if r.overrun() {
            return Err(Corrupt);
        }
        match r.bits(4) {
            0 => out.resize(out.len() + r.bits(4) as usize + 1, 0),
            v => out.push(v as u8),
        }
    }
    if out.len() == count { Ok(out) } else { Err(Corrupt) }
}

// ----------------------------------------------------------------- matching

/// A hash chain: `head[key]` is the latest position with that 3-byte key and
/// `prev[pos]` links back to the one before it.
struct Chain {
    head: HashMap<u32, i32>,
    prev: Vec<i32>,
}

impl Chain {
    fn new(n: usize) -> Self {
        Chain { head: HashMap::new(), prev: vec![-1; n] }
    }
    fn add(&mut self, key: u32, pos: usize) {
        self.prev[pos] = self.head.insert(key, pos as i32).unwrap_or(-1);
    }
    /// Positions with this key, most recent first, at most DEPTH of them.
    fn candidates(&self, key: u32) -> impl Iterator<Item = usize> + '_ {
        let first = self.head.get(&key).copied().unwrap_or(-1);
        // -1 means "no earlier position"; stop there instead of indexing with it.
        std::iter::successors((first >= 0).then_some(first), |&j| Some(self.prev[j as usize]).filter(|&p| p >= 0))
            .take(DEPTH)
            .map(|j| j as usize)
    }
}

fn key3(a: u8, b: u8, c: u8) -> u32 {
    (a as u32) << 16 | (b as u32) << 8 | c as u32
}

/// Greedy LZ77 over `t` with forward and mirrored candidates.  `syms` holds
/// literals (0-255), match lengths (254 + length) and a final EOB; `matches`
/// holds (distance, mirrored) for each match in order.
fn tokenize(t: &[u8]) -> (Vec<u16>, Vec<(usize, bool)>) {
    let n = t.len();
    let (mut syms, mut matches) = (Vec::new(), Vec::new());
    let (mut fwd, mut mir) = (Chain::new(n), Chain::new(n));
    let mut i = 0;
    while i < n {
        let (mut best, mut best_dist, mut best_mir) = (0, 0, false);
        if i + MIN_MATCH <= n {
            let key = key3(t[i], t[i + 1], t[i + 2]);
            let room = MAX_MATCH.min(n - i);
            for j in fwd.candidates(key) {
                let l = 3 + (3..room).take_while(|&l| t[j + l] == t[i + l]).count();
                if l > best {
                    (best, best_dist, best_mir) = (l, i - j, false);
                    if l == room {
                        break;
                    }
                }
            }
            if best < room {
                for j in mir.candidates(key) {
                    let lim = room.min(j + 1);
                    let l = 3 + (3..lim).take_while(|&l| t[j - l] == t[i + l]).count();
                    if l > best {
                        (best, best_dist, best_mir) = (l, i - j, true);
                        if l == room {
                            break;
                        }
                    }
                }
            }
        }
        let end = if best >= MIN_MATCH {
            syms.push((254 + best) as u16);
            matches.push((best_dist, best_mir));
            i + best
        } else {
            syms.push(t[i] as u16);
            i + 1
        };
        while i < end {
            // index every position we step over
            if i + MIN_MATCH <= n {
                fwd.add(key3(t[i], t[i + 1], t[i + 2]), i);
            }
            if i >= 2 {
                mir.add(key3(t[i], t[i - 1], t[i - 2]), i);
            }
            i += 1;
        }
    }
    syms.push(EOB as u16);
    (syms, matches)
}

fn pack_block(data: &[u8]) -> Vec<u8> {
    let mid = data.len() / 2;
    // middle -> end, then middle -> start
    let t: Vec<u8> = data[mid..].iter().chain(data[..mid].iter().rev()).copied().collect();
    let (syms, matches) = tokenize(&t);

    let mut lfreq = vec![0usize; NLIT];
    for &s in &syms {
        lfreq[s as usize] += 1;
    }
    let mut dfreq = vec![0usize; 2 * NDIST];
    // (symbol, extra bits value, extra bit count) per match
    let dtok: Vec<(usize, u32, u32)> = matches
        .iter()
        .map(|&(dist, mirrored)| {
            let d = dist as u32 - 1;
            let c = 32 - d.leading_zeros(); // bit length of d
            let sym = c as usize + if mirrored { NDIST } else { 0 };
            dfreq[sym] += 1;
            if c <= 1 { (sym, 0, 0) } else { (sym, d - (1 << (c - 1)), c - 1) }
        })
        .collect();

    let (llen, dlen) = (code_lengths(&lfreq), code_lengths(&dfreq));
    let (lcode, dcode) = (canonical(&llen), canonical(&dlen));
    let mut w = BitWriter::default();
    write_lengths(&mut w, &llen);
    write_lengths(&mut w, &dlen);
    let mut next = dtok.iter();
    for &s in &syms {
        let s = s as usize;
        w.put(lcode[s], llen[s] as u32);
        if s > EOB {
            let &(ds, extra, ebits) = next.next().expect("one distance per match");
            w.put(dcode[ds], dlen[ds] as u32);
            if ebits > 0 {
                w.put(extra, ebits);
            }
        }
    }
    w.finish()
}

fn unpack_block(buf: &[u8], n: usize) -> Result<Vec<u8>, Corrupt> {
    let mut r = BitReader { src: buf, pos: 0, acc: 0, nb: 0 };
    let ll = read_lengths(&mut r, NLIT)?;
    let dl = read_lengths(&mut r, 2 * NDIST)?;
    let (ltab, dtab) = (decode_table(&ll)?, decode_table(&dl)?);
    let mut out: Vec<u8> = Vec::with_capacity(n);
    loop {
        if r.overrun() || out.len() > n {
            return Err(Corrupt);
        }
        let e = ltab[r.peek()];
        if e == 0 {
            return Err(Corrupt);
        }
        r.take((e & 15) as u32);
        let sym = (e >> 4) as usize;
        if sym < 256 {
            out.push(sym as u8);
            continue;
        }
        if sym == EOB {
            break;
        }
        let length = sym - 254;
        let e = dtab[r.peek()];
        if e == 0 {
            return Err(Corrupt);
        }
        r.take((e & 15) as u32);
        let mut c = (e >> 4) as usize;
        let mirrored = c >= NDIST;
        if mirrored {
            c -= NDIST;
        }
        let d = if c <= 1 { c } else { (1 << (c - 1)) + r.bits(c as u32 - 1) as usize };
        // `checked_sub` returns None instead of wrapping below zero.
        let j = out.len().checked_sub(d + 1).ok_or(Corrupt)?;
        if mirrored {
            if length > j + 1 {
                return Err(Corrupt);
            }
            for k in 0..length {
                out.push(out[j - k]);
            }
        } else {
            for k in 0..length {
                out.push(out[j + k]); // byte by byte, so overlapping copies work
            }
        }
    }
    if out.len() != n {
        return Err(Corrupt);
    }
    let right = n - n / 2;
    // undo the middle-out split
    Ok(out[right..].iter().rev().chain(out[..right].iter()).copied().collect())
}

// --------------------------------------------------------------- public API

pub fn compress(data: &[u8]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    for raw in data.chunks(BLOCK) {
        let packed = if raw.len() >= 16 { Some(pack_block(raw)) } else { None };
        let (mode, body) = match &packed {
            Some(p) if p.len() < raw.len() => (PACKED, p.as_slice()),
            _ => (STORED, raw), // incompressible: store as-is
        };
        out.push(mode);
        out.extend((raw.len() as u32).to_be_bytes());
        out.extend((body.len() as u32).to_be_bytes());
        out.extend(body);
    }
    out
}

pub fn decompress(blob: &[u8]) -> Result<Vec<u8>, Corrupt> {
    let mut rest = blob.strip_prefix(MAGIC).ok_or(Corrupt)?;
    let mut out = Vec::new();
    while !rest.is_empty() {
        if rest.len() < 9 {
            return Err(Corrupt);
        }
        let mode = rest[0];
        let n = u32::from_be_bytes(rest[1..5].try_into().unwrap()) as usize;
        let m = u32::from_be_bytes(rest[5..9].try_into().unwrap()) as usize;
        if m > rest.len() - 9 || n > BLOCK {
            return Err(Corrupt);
        }
        let body = &rest[9..9 + m];
        rest = &rest[9 + m..];
        match mode {
            STORED if n == m => out.extend(body),
            PACKED => out.extend(unpack_block(body, n)?),
            _ => return Err(Corrupt),
        }
    }
    Ok(out)
}
