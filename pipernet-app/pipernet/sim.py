"""The simulation: a fleet of virtual nodes plus a god's-eye view of them."""

from __future__ import annotations

import asyncio
import collections
import hashlib
import random
import time
from pathlib import Path

from . import bench, crypto, files, sites
from .network import SimNetwork
from .node import K, REPLICAS, Node

# New nodes take the next kind from this fixed cycle (7 phones, 6 fridges,
# 5 laptops, 2 servers per 20).  No randomness, so the Python, Go and Rust
# versions build the exact same network from the same seed.
KINDS = (
    "phone fridge laptop phone fridge server phone laptop fridge phone "
    "laptop phone fridge laptop phone fridge server phone laptop fridge"
).split()
TICK = 2.0
DEMO_SITE = Path(__file__).parent / "demo_site"


class Simulation:
    def __init__(
        self,
        nodes: int = 24,
        seed: int | None = 7,
        latency_ms: tuple[int, int] = (25, 90),
        loss: float = 0.0,
    ) -> None:
        self.seed = seed
        self.rng = random.Random(seed)
        self.net = SimNetwork(latency_ms=latency_ms, loss=loss, seed=seed)
        self.net.sinks.append(self._on_event)
        self.nodes: dict[str, Node] = {}
        self.files: list[dict] = []
        self.sites: dict[str, dict] = {}
        self.log: collections.deque[dict] = collections.deque(maxlen=200)
        self._initial = nodes
        self._counts: collections.Counter[str] = collections.Counter()
        self._subs: set[asyncio.Queue] = set()
        self._tasks: dict[str, asyncio.Task] = {}
        self._site_cache: dict[str, tuple[float, dict]] = {}
        self._file_seq = 0
        self.gateway_port: int | None = None  # set by the HTTP server

    # ---------------------------------------------------------------- events

    def _on_event(self, ev: dict) -> None:
        if ev["t"] != "rpc":
            self.log.append(ev)
        for q in self._subs:
            if q.qsize() < 5000:
                q.put_nowait(ev)

    def subscribe(self) -> asyncio.Queue:
        q: asyncio.Queue = asyncio.Queue()
        self._subs.add(q)
        return q

    def unsubscribe(self, q: asyncio.Queue) -> None:
        self._subs.discard(q)

    def say(self, text: str, **data) -> None:
        self.net.emit("log", text=text, **data)

    # ----------------------------------------------------------------- nodes

    def node(self, name: str) -> Node:
        try:
            return self.nodes[name]
        except KeyError:
            raise LookupError(f"no node named '{name}'") from None

    def pick(self, name: str | None = None) -> Node:
        """The named node, or any online node when no name is given."""
        if name:
            node = self.node(name)
            if not node.online:
                raise LookupError(f"{name} is offline")
            return node
        for node in self.nodes.values():
            if node.online:
                return node
        raise LookupError("every node is offline")

    def _new_node(self, kind: str | None = None) -> Node:
        kind = kind if kind in set(KINDS) else KINDS[len(self.nodes) % len(KINDS)]
        self._counts[kind] += 1
        name = f"{kind}-{self._counts[kind]:02d}"
        seed = None if self.seed is None else hashlib.sha256(f"{self.seed}:{name}".encode()).digest()
        node = Node(self.net, name, kind, seed)
        self.nodes[name] = node
        return node

    def _online_contact(self, exclude: Node):
        for n in self.nodes.values():
            if n.online and n is not exclude:
                return n.contact
        return None

    async def _maintain_loop(self, node: Node) -> None:
        rng = random.Random(node.id)
        while True:
            await asyncio.sleep(TICK * rng.uniform(0.7, 1.3))
            try:
                await node.maintain()
            except Exception as exc:  # keep the node alive, but say so
                self.say(f"{node.name}: maintenance error: {exc!r}", level="warn")

    async def start(self, demo: bool = True, maintain: bool = True) -> None:
        """Build the network instantly and silently, then switch on latency."""
        latency, self.net.latency_ms, self.net.quiet = self.net.latency_ms, (0, 0), True
        for _ in range(self._initial):
            node = self._new_node()
            await node.bootstrap(self._online_contact(node))
        for node in self.nodes.values():  # second pass fills out routing tables
            await node.lookup(self.rng.getrandbits(crypto.ID_BITS))
        if demo:
            await self._seed_demo()
        self.net.latency_ms, self.net.quiet = latency, False
        if maintain:
            for node in self.nodes.values():
                self._tasks[node.name] = asyncio.create_task(self._maintain_loop(node))
        self.say(f"PiperNet is up: {len(self.nodes)} nodes")

    async def stop(self) -> None:
        for t in self._tasks.values():
            t.cancel()
        await asyncio.gather(*self._tasks.values(), return_exceptions=True)
        self._tasks.clear()

    async def _seed_demo(self) -> None:
        names = list(self.nodes)
        if DEMO_SITE.is_dir():
            content = {
                p.relative_to(DEMO_SITE).as_posix(): p.read_bytes() for p in DEMO_SITE.rglob("*") if p.is_file()
            }
            await self.publish("welcome", content, names[0])
        await self.put_file("manifesto.txt", bench.sample("text", 48_000), names[1 % len(names)])
        if len(names) >= 4:
            await self.send(names[2], names[3], "Is this thing on?")
            await self.send(names[3], names[2], "Loud and clear. No servers involved.")

    async def add_node(self, kind: str | None = None) -> Node:
        node = self._new_node(kind)
        await node.bootstrap(self._online_contact(node))
        self._tasks[node.name] = asyncio.create_task(self._maintain_loop(node))
        self.net.emit("node", node=node.name, state="joined")
        return node

    def kill(self, name: str) -> None:
        node = self.node(name)
        if node.online:
            node.online = False
            self.net.emit("node", node=name, state="offline")

    async def revive(self, name: str) -> None:
        node = self.node(name)
        if node.online:
            return
        node.online = True
        self.net.emit("node", node=name, state="online")
        await node.bootstrap(self._online_contact(node))
        got = await node.check_mailbox()
        if got:
            self.say(f"{name} collected {got} message(s) from its mailbox")

    # ----------------------------------------------------------------- files

    async def put_file(self, name: str, data: bytes, via: str | None = None) -> dict:
        node = self.pick(via)
        info = await files.put_file(node, name, data)
        self._file_seq += 1
        entry = dict(info, id=self._file_seq, via=node.name, ts=time.time())
        self.files.append(entry)
        self.net.emit("file", name=name, via=node.name, size=info["size"], stored=info["stored"])
        return entry

    async def get_file(self, link: str, via: str | None = None) -> tuple[dict, bytes]:
        return await files.get_file(self.pick(via), link)

    def file(self, file_id: int) -> dict:
        for f in self.files:
            if f["id"] == file_id:
                return f
        raise LookupError(f"no file with id {file_id}")

    # -------------------------------------------------------------- messages

    async def send(self, src: str, dst: str, text: str) -> dict:
        return await self.pick(src).send_message(self.node(dst).id, text)

    def messages(self) -> list[dict]:
        received = {(n.name, m["id"]): m["via"] for n in self.nodes.values() for m in n.inbox}
        out = []
        for n in self.nodes.values():
            for m in n.sent:
                out.append(dict(m, **{"from": n.name, "received": received.get((m["to"], m["id"]))}))
        return sorted(out, key=lambda m: m["ts"])[-200:]

    # ----------------------------------------------------------------- sites

    async def publish(self, name: str, content: dict[str, bytes], via: str | None = None) -> dict:
        node = self.pick(via)
        info = await sites.publish(node, name, content)
        self.sites[info["name"]] = dict(info, via=node.name, ts=time.time())
        self._site_cache.pop(info["name"], None)
        self.net.emit("site", name=info["name"], via=node.name, files=len(info["files"]))
        return self.sites[info["name"]]

    async def site_file(self, name: str, path: str, via: str | None = None) -> bytes:
        """Gateway fetch: resolve the name and pull one file off the network."""
        node = self.pick(via)
        cached = self._site_cache.get(name)
        if cached and cached[0] > time.monotonic():
            index = cached[1]
        else:
            index = await sites.load_index(node, await sites.resolve(node, name))
            self._site_cache[name] = (time.monotonic() + 10, index)
        return await sites.fetch(node, index, path)

    # -------------------------------------------------------------- snapshot

    def snapshot(self) -> dict:
        holders: dict[str, list[str]] = collections.defaultdict(list)
        nodes = []
        for n in self.nodes.values():
            for key in n.blocks:
                holders[crypto.key_hex(key)].append(n.name)
            nodes.append(
                {
                    "name": n.name,
                    "kind": n.kind,
                    "id": crypto.key_hex(n.id),
                    "online": n.online,
                    "peers": [c.name for c in n.table.all()],
                    "blocks": len(n.blocks),
                    "bytes": n.stored_bytes,
                    "records": len(n.records),
                    "inbox": len(n.inbox),
                    "mailbox": sum(len(v) for v in n.mailbox.values()),
                }
            )
        online = {n.name for n in self.nodes.values() if n.online}

        def placement(blocks: list[str]) -> dict:
            reps = [sum(h in online for h in holders.get(b, ())) for b in blocks]
            held = collections.Counter(h for b in blocks for h in holders.get(b, ()))
            return {"replicas": reps, "holders": dict(held)}

        live = [sum(h in online for h in hs) for hs in holders.values()]
        want = min(REPLICAS, len(online)) or 1
        return {
            "nodes": nodes,
            "files": [
                {k: f[k] for k in ("id", "name", "size", "stored", "via", "ts")} | placement(f["blocks"])
                for f in self.files
            ],
            "sites": [
                {k: s[k] for k in ("name", "files", "size", "stored", "via")} | placement(s["blocks"])
                for s in self.sites.values()
            ],
            "health": {
                "blocks": len(live),
                "healthy": sum(r >= want for r in live),
                "degraded": sum(0 < r < want for r in live),
                "lost": sum(r == 0 for r in live),
            },
            "net": {
                "latency_ms": list(self.net.latency_ms),
                "loss": self.net.loss,
                "rpcs": self.net.rpc_count,
                "bytes": self.net.byte_count,
            },
            "config": {
                "k": K,
                "replicas": REPLICAS,
                "chunk": files.CHUNK,
                "kinds": sorted(set(KINDS)),
                "gateway_port": self.gateway_port,
            },
        }
