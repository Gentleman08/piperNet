"""The simulated wire.

Every virtual node lives in one process; an RPC is a function call wrapped in
simulated latency, packet loss and timeouts.  Each RPC is also published as an
event so the dashboard can animate it.
"""

from __future__ import annotations

import asyncio
import random
import time
from typing import Any, Callable


class Unreachable(Exception):
    """The RPC timed out: peer offline, unknown, or the packet was lost."""


def _sizeof(obj: Any) -> int:
    if isinstance(obj, (bytes, bytearray, str)):
        return len(obj)
    if isinstance(obj, dict):
        return sum(_sizeof(v) for v in obj.values()) + 8 * len(obj)
    if isinstance(obj, (list, tuple)):
        return sum(_sizeof(v) for v in obj)
    return 8


class SimNetwork:
    def __init__(self, latency_ms: tuple[int, int] = (25, 90), loss: float = 0.0, seed: int | None = None) -> None:
        self.latency_ms = latency_ms
        self.loss = loss
        self.rng = random.Random(seed)
        self.nodes: dict[int, Any] = {}
        self.sinks: list[Callable[[dict], None]] = []
        self.quiet = False  # suppress events (used while bootstrapping)
        self.rpc_count = 0
        self.byte_count = 0

    def register(self, node) -> None:
        self.nodes[node.id] = node

    def emit(self, kind: str, **data) -> None:
        if self.quiet:
            return
        ev = {"t": kind, "ts": time.time(), **data}
        for sink in self.sinks:
            sink(ev)

    def _delay(self) -> float:
        lo, hi = self.latency_ms
        return self.rng.uniform(lo, hi) / 1000 if hi > 0 else 0.0

    @property
    def timeout(self) -> float:
        return self.latency_ms[1] * 3 / 1000

    async def rpc(self, src, dst_id: int, method: str, payload: dict) -> dict:
        if not src.online:
            raise Unreachable("sender is offline")
        dst = self.nodes.get(dst_id)
        out = self._delay()
        size = _sizeof(payload)
        ok = dst is not None and dst.online and self.rng.random() >= self.loss
        self.rpc_count += 1
        self.byte_count += size
        self.emit(
            "rpc", src=src.name, dst=dst.name if dst else None, m=method, ok=ok, ms=round(out * 2000), n=size
        )
        if not ok:
            await asyncio.sleep(self.timeout)
            raise Unreachable(method)
        await asyncio.sleep(out)
        if not dst.online:
            raise Unreachable(method)
        result = dst.handle(src.contact, method, payload)
        self.byte_count += _sizeof(result)
        await asyncio.sleep(self._delay())
        return result
