"""Compression benchmark and Weissman score.

    W = alpha * (r / r_ref) * (log T_ref / log T)

r is the compression ratio and T the time to compress; the reference codec is
zlib (level 6).  Times are taken in microseconds so the logarithms stay
positive.  A score above 1.0 beats the reference.
"""

from __future__ import annotations

import bz2
import json
import lzma
import math
import random
import time
import zlib
from pathlib import Path

from . import middleout

CODECS = {
    "middle-out": (middleout.compress, middleout.decompress),
    "zlib": (lambda d: zlib.compress(d, 6), zlib.decompress),
    "bz2": (bz2.compress, bz2.decompress),
    "lzma": (lzma.compress, lzma.decompress),
}
REFERENCE = "zlib"
BENCH_LIMIT = 256 * 1024


def weissman(ratio: float, secs: float, ref_ratio: float, ref_secs: float, alpha: float = 1.0) -> float:
    t = max(secs * 1e6, 2.0)
    t_ref = max(ref_secs * 1e6, 2.0)
    return alpha * (ratio / ref_ratio) * (math.log(t_ref) / math.log(t))


def run(data: bytes) -> list[dict]:
    rows = []
    for name, (comp, decomp) in CODECS.items():
        t0 = time.perf_counter()
        packed = comp(data)
        t1 = time.perf_counter()
        ok = decomp(packed) == data
        t2 = time.perf_counter()
        rows.append(
            {
                "codec": name,
                "size": len(packed),
                "ratio": len(data) / max(len(packed), 1),
                "compress_s": t1 - t0,
                "decompress_s": t2 - t1,
                "ok": ok,
            }
        )
    ref = next(r for r in rows if r["codec"] == REFERENCE)
    for r in rows:
        r["weissman"] = weissman(r["ratio"], r["compress_s"], ref["ratio"], ref["compress_s"])
    return rows


# ------------------------------------------------------------------- samples

_WORDS = (
    "the network is the computer and every device a node data moves from peer to peer "
    "without a centre compress encrypt scatter and reassemble storage is shared trust is "
    "math latency is the enemy middle out beats top down and bottom up a new internet "
    "decentralised resilient private owned by the people who use it"
).split()


def _text(rng: random.Random, n: int) -> bytes:
    out, size = [], 0
    while size < n:
        k = rng.randint(6, 14)
        s = " ".join(rng.choice(_WORDS) for _ in range(k)).capitalize() + ". "
        out.append(s)
        size += len(s)
    return "".join(out).encode()[:n]


def _logs(rng: random.Random, n: int) -> bytes:
    out, size, ts = [], 0, 1_700_000_000
    while size < n:
        ts += rng.randint(0, 3)
        line = json.dumps(
            {
                "ts": ts,
                "node": f"fridge-{rng.randint(1, 12):02d}",
                "rpc": rng.choice(["find_node", "store", "find_value", "ping"]),
                "ms": rng.randint(18, 140),
                "ok": rng.random() > 0.04,
            }
        )
        out.append(line + "\n")
        size += len(line) + 1
    return "".join(out).encode()[:n]


def _source(_rng: random.Random, n: int) -> bytes:
    here = Path(__file__).parent
    blob = b"".join(p.read_bytes() for p in sorted(here.glob("*.py")))
    return blob[:n]


def _dna(rng: random.Random, n: int) -> bytes:
    """Sequence rich in reverse repeats, where mirrored matches pay off."""
    out = bytearray()
    while len(out) < n:
        seg = bytes(rng.choice(b"ACGT") for _ in range(rng.randint(40, 400)))
        out += seg
        if rng.random() < 0.6:
            out += seg[::-1]
    return bytes(out[:n])


def _random(rng: random.Random, n: int) -> bytes:
    return rng.randbytes(n)


SAMPLES = {
    "text": ("English-like prose", _text),
    "logs": ("JSON log lines", _logs),
    "source": ("PiperNet's own source code", _source),
    "dna": ("Sequence with reverse repeats", _dna),
    "random": ("Random bytes (incompressible)", _random),
}


def sample(name: str, size: int = 64 * 1024) -> bytes:
    return SAMPLES[name][1](random.Random(1234), size)


def format_table(rows: list[dict], original: int) -> str:
    lines = [f"{'codec':<12}{'bytes':>10}{'ratio':>8}{'comp ms':>10}{'decomp ms':>11}{'Weissman':>10}"]
    for r in rows:
        lines.append(
            f"{r['codec']:<12}{r['size']:>10}{r['ratio']:>8.2f}{r['compress_s'] * 1e3:>10.1f}"
            f"{r['decompress_s'] * 1e3:>11.1f}{r['weissman']:>10.3f}"
        )
    lines.append(f"original: {original} bytes; reference codec: {REFERENCE}")
    return "\n".join(lines)
