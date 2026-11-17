"""A PiperNet node: Kademlia routing, block/record storage and mailboxes."""

from __future__ import annotations

import asyncio
import json
import os
import random
import time
from dataclasses import dataclass

from . import crypto
from .crypto import ID_BITS, hkey
from .network import SimNetwork, Unreachable

K = 8  # routing bucket size and lookup width
ALPHA = 3  # parallel queries per lookup round
REPLICAS = 3  # copies kept of every block, record and mailbox item
MAILBOX_TTL = 3600.0
MAILBOX_CAP = 200


class NotFound(Exception):
    pass


@dataclass(frozen=True)
class Contact:
    id: int
    name: str
    box_pub: bytes
    sign_pub: bytes


class RoutingTable:
    """Kademlia k-buckets: one bucket per shared-prefix length."""

    def __init__(self, own_id: int) -> None:
        self.own_id = own_id
        self.buckets: list[dict[int, Contact]] = [{} for _ in range(ID_BITS)]
        self.seen: dict[int, float] = {}

    def _bucket(self, cid: int) -> dict[int, Contact]:
        return self.buckets[(cid ^ self.own_id).bit_length() - 1]

    def add(self, c: Contact) -> None:
        if c.id == self.own_id:
            return
        b = self._bucket(c.id)
        if c.id in b:
            del b[c.id]  # re-insert to mark most recently seen
        elif len(b) >= K:
            return  # bucket full; dead entries are evicted when a call fails
        b[c.id] = c
        self.seen[c.id] = time.monotonic()

    def remove(self, cid: int) -> None:
        if cid != self.own_id:
            self._bucket(cid).pop(cid, None)
            self.seen.pop(cid, None)

    def get(self, cid: int) -> Contact | None:
        return None if cid == self.own_id else self._bucket(cid).get(cid)

    def all(self) -> list[Contact]:
        return [c for b in self.buckets for c in b.values()]

    def closest(self, target: int, n: int = K) -> list[Contact]:
        return sorted(self.all(), key=lambda c: c.id ^ target)[:n]

    def stalest(self, n: int) -> list[Contact]:
        return sorted(self.all(), key=lambda c: self.seen.get(c.id, 0))[:n]


# ------------------------------------------------------------ signed records


def profile_key(node_id: int) -> int:
    return hkey(b"profile:" + node_id.to_bytes(crypto.ID_BYTES, "big"))


def name_key(name: str) -> int:
    return hkey(b"name:" + name.lower().encode())


def _signed(identity: crypto.Identity, body: dict) -> dict:
    body = dict(body, sign_pub=identity.sign_pub.hex())
    return dict(body, sig=identity.sign(crypto.canonical(body)).hex())


def make_profile(identity: crypto.Identity, name: str) -> dict:
    return _signed(
        identity,
        {"kind": "profile", "name": name, "box_pub": identity.box_pub.hex(), "seq": time.time_ns()},
    )


def make_name(identity: crypto.Identity, name: str, target: str) -> dict:
    return _signed(identity, {"kind": "name", "name": name.lower(), "target": target, "seq": time.time_ns()})


def valid_record(key: int, rec: dict, existing: dict | None = None) -> bool:
    """Check a record's signature, that it belongs under `key`, and that it
    may replace `existing` (same owner, newer sequence number)."""
    try:
        body = {k: v for k, v in rec.items() if k != "sig"}
        sign_pub = bytes.fromhex(rec["sign_pub"])
        if not crypto.verify(sign_pub, bytes.fromhex(rec["sig"]), crypto.canonical(body)):
            return False
        if rec["kind"] == "profile":
            if key != profile_key(crypto.node_id_for(sign_pub)):
                return False
        elif rec["kind"] == "name":
            if key != name_key(rec["name"]):
                return False
        else:
            return False
        if existing is not None:
            if existing["sign_pub"] != rec["sign_pub"]:
                return False  # names are first-come: only the owner may update
            if rec["seq"] < existing["seq"]:
                return False
        return True
    except (KeyError, ValueError, TypeError):
        return False


# ---------------------------------------------------------------------- node


class Node:
    def __init__(self, net: SimNetwork, name: str, kind: str = "laptop", seed: bytes | None = None) -> None:
        self.net = net
        self.name = name
        self.kind = kind
        self.identity = crypto.Identity(seed)
        self.id = self.identity.node_id
        self.contact = Contact(self.id, name, self.identity.box_pub, self.identity.sign_pub)
        self.table = RoutingTable(self.id)
        self.online = True
        self.blocks: dict[int, bytes] = {}
        self.records: dict[int, dict] = {}
        self.mailbox: dict[int, list[tuple[float, bytes]]] = {}
        self.inbox: list[dict] = []
        self.sent: list[dict] = []
        self._seen_msgs: set[str] = set()
        self._repair: set[int] = set()
        self._rng = random.Random(self.id)
        net.register(self)

    # ------------------------------------------------------------- transport

    async def call(self, c: Contact, method: str, **payload) -> dict:
        """RPC with one retry. Updates the routing table either way."""
        for attempt in (0, 1):
            try:
                res = await self.net.rpc(self, c.id, method, payload)
                self.table.add(c)
                return res
            except Unreachable:
                if not self.online:
                    raise
                if attempt:
                    self._peer_dead(c.id)
                    raise
        raise Unreachable(method)

    def _peer_dead(self, cid: int) -> None:
        """A peer stopped answering: queue repair of what it was holding."""
        if self.table.get(cid) is None:
            return
        me = self.contact
        for key in list(self.blocks) + list(self.records):
            near = sorted(self.table.closest(key, REPLICAS) + [me], key=lambda c: c.id ^ key)[:REPLICAS]
            if any(c.id == cid for c in near):
                self._repair.add(key)
        self.table.remove(cid)

    def handle(self, sender: Contact, method: str, p: dict) -> dict:
        self.table.add(sender)
        return getattr(self, "rpc_" + method)(sender, **p)

    # ---------------------------------------------------------- RPC handlers

    def rpc_ping(self, sender: Contact) -> dict:
        return {"ok": True}

    def rpc_find_node(self, sender: Contact, target: int) -> dict:
        return {"nodes": [c for c in self.table.closest(target) if c.id != sender.id]}

    def rpc_find_value(self, sender: Contact, target: int, want: str) -> dict:
        value = self.blocks.get(target) if want == "block" else self.records.get(target)
        res = self.rpc_find_node(sender, target)
        if value is not None:
            res["value"] = value
        return res

    def rpc_has(self, sender: Contact, key: int) -> dict:
        rec = self.records.get(key)
        return {"has": key in self.blocks, "seq": rec["seq"] if rec else -1}

    def rpc_store(self, sender: Contact, key: int, value: bytes) -> dict:
        if hkey(value) != key:
            return {"ok": False}
        self.blocks[key] = value
        return {"ok": True}

    def rpc_store_record(self, sender: Contact, key: int, record: dict) -> dict:
        if not valid_record(key, record, self.records.get(key)):
            return {"ok": False}
        self.records[key] = record
        return {"ok": True}

    def rpc_deliver(self, sender: Contact, blob: bytes) -> dict:
        return {"ok": self._receive(blob, via="direct")}

    def rpc_mailbox_put(self, sender: Contact, recipient: int, blob: bytes) -> dict:
        box = self.mailbox.setdefault(recipient, [])
        if len(box) >= MAILBOX_CAP or len(blob) > 64 * 1024:
            return {"ok": False}
        box.append((time.time(), blob))
        return {"ok": True}

    def rpc_mailbox_get(self, sender: Contact) -> dict:
        # The simulated transport authenticates `sender`; a real network would
        # need a signed challenge here before handing the mailbox over.
        items = self.mailbox.pop(sender.id, [])
        return {"items": [blob for _, blob in items]}

    # ---------------------------------------------------------------- lookup

    async def _query(self, c: Contact, target: int, want: str | None):
        try:
            if want:
                return await self.call(c, "find_value", target=target, want=want)
            return await self.call(c, "find_node", target=target)
        except Unreachable:
            return None

    async def lookup(self, target: int, want: str | None = None):
        """Iterative Kademlia lookup.

        Returns (value, closest_live_contacts). `want` is None, "block" or
        "record"; block lookups stop at the first valid copy, record lookups
        run to completion and return the newest valid record.
        """
        best = None
        if want == "block" and target in self.blocks:
            return self.blocks[target], []
        if want == "record":
            best = self.records.get(target)
        short = {c.id: c for c in self.table.closest(target)}
        queried: set[int] = set()
        dead: set[int] = set()
        while True:
            cands = sorted((c for c in short.values() if c.id not in dead), key=lambda c: c.id ^ target)[:K]
            todo = [c for c in cands if c.id not in queried][:ALPHA]
            if not todo:
                break
            queried.update(c.id for c in todo)
            results = await asyncio.gather(*(self._query(c, target, want) for c in todo))
            for c, r in zip(todo, results):
                if r is None:
                    dead.add(c.id)
                    continue
                for nc in r["nodes"]:
                    if nc.id != self.id:
                        short.setdefault(nc.id, nc)
                v = r.get("value")
                if v is None:
                    continue
                if want == "block" and hkey(v) == target:
                    return v, cands
                if want == "record" and valid_record(target, v):
                    if best is None or (v["sign_pub"] == best["sign_pub"] and v["seq"] > best["seq"]):
                        best = v
        return best, cands

    def _targets(self, key: int, closest: list[Contact]) -> list[Contact]:
        return sorted(closest + [self.contact], key=lambda c: c.id ^ key)[:REPLICAS]

    async def bootstrap(self, seed: Contact | None) -> None:
        if seed is not None and seed.id != self.id:
            self.table.add(seed)
        await self.lookup(self.id)
        await self.put_record(profile_key(self.id), make_profile(self.identity, self.name))

    # ---------------------------------------------------------------- blocks

    async def put_block(self, data: bytes) -> int:
        key = hkey(data)
        _, closest = await self.lookup(key)
        stored = 0

        async def send(c: Contact) -> None:
            nonlocal stored
            if c.id == self.id:
                self.blocks[key] = data
                stored += 1
                return
            try:
                if (await self.call(c, "store", key=key, value=data))["ok"]:
                    stored += 1
            except Unreachable:
                pass

        await asyncio.gather(*(send(c) for c in self._targets(key, closest)))
        if not stored:
            raise Unreachable("no node accepted the block")
        return key

    async def get_block(self, key: int) -> bytes:
        value, _ = await self.lookup(key, "block")
        if value is None:
            raise NotFound(f"block {crypto.key_hex(key)[:12]} not found")
        return value

    # --------------------------------------------------------------- records

    async def put_record(self, key: int, record: dict) -> None:
        current, closest = await self.lookup(key, "record")
        if not valid_record(key, record, current):
            raise PermissionError("record rejected: name is owned by another key")
        accepted = 0
        for c in self._targets(key, closest):
            if c.id == self.id:
                self.records[key] = record
                accepted += 1
                continue
            try:
                accepted += (await self.call(c, "store_record", key=key, record=record))["ok"]
            except Unreachable:
                pass
        if not accepted:
            raise PermissionError("record rejected by the network")

    async def get_record(self, key: int) -> dict:
        value, _ = await self.lookup(key, "record")
        if value is None:
            raise NotFound("record not found")
        return value

    # ------------------------------------------------------------- messaging

    async def _find_contact(self, node_id: int) -> Contact:
        c = self.table.get(node_id)
        if c:
            return c
        rec = await self.get_record(profile_key(node_id))
        return Contact(node_id, rec["name"], bytes.fromhex(rec["box_pub"]), bytes.fromhex(rec["sign_pub"]))

    async def send_message(self, to_id: int, text: str) -> dict:
        """End-to-end encrypted message. Delivered directly when the recipient
        is online, otherwise left in mailboxes on the nodes closest to it."""
        to = await self._find_contact(to_id)
        body = {
            "id": os.urandom(8).hex(),
            "from": crypto.key_hex(self.id),
            "from_name": self.name,
            "to": crypto.key_hex(to_id),
            "ts": time.time(),
            "text": text,
        }
        blob = crypto.seal(to.box_pub, json.dumps(_signed(self.identity, body)).encode())
        status = "delivered"
        try:
            await self.call(to, "deliver", blob=blob)
        except Unreachable:
            status = "mailboxed"
            _, closest = await self.lookup(to_id)
            held = 0
            for c in self._targets(to_id, [c for c in closest if c.id != to_id]):
                if c.id == self.id:
                    self.rpc_mailbox_put(self.contact, to_id, blob)
                    held += 1
                    continue
                try:
                    held += (await self.call(c, "mailbox_put", recipient=to_id, blob=blob))["ok"]
                except Unreachable:
                    pass
            if not held:
                raise Unreachable("no node would hold the message")
        rec = {"id": body["id"], "to": to.name, "text": text, "ts": body["ts"], "status": status}
        self.sent.append(rec)
        self.net.emit("msg", src=self.name, dst=to.name, status=status, id=body["id"])
        return rec

    def _receive(self, blob: bytes, via: str) -> bool:
        try:
            env = json.loads(self.identity.open(blob))
            sign_pub = bytes.fromhex(env["sign_pub"])
            body = {k: v for k, v in env.items() if k != "sig"}
            if not crypto.verify(sign_pub, bytes.fromhex(env["sig"]), crypto.canonical(body)):
                return False
            if crypto.key_hex(crypto.node_id_for(sign_pub)) != env["from"] or env["to"] != crypto.key_hex(self.id):
                return False
        except (crypto.CryptoError, ValueError, KeyError, TypeError):
            return False
        if env["id"] not in self._seen_msgs:
            self._seen_msgs.add(env["id"])
            self.inbox.append(
                {"id": env["id"], "from": env["from_name"], "text": env["text"], "ts": env["ts"], "via": via}
            )
            self.net.emit("inbox", node=self.name, src=env["from_name"], via=via, id=env["id"])
        return True

    async def check_mailbox(self) -> int:
        """Collect messages left for us while we were offline."""
        _, closest = await self.lookup(self.id)
        before = len(self.inbox)
        for _, blob in self.mailbox.pop(self.id, []):
            self._receive(blob, via="mailbox")
        for c in closest:
            try:
                for blob in (await self.call(c, "mailbox_get"))["items"]:
                    self._receive(blob, via="mailbox")
            except Unreachable:
                pass
        return len(self.inbox) - before

    # ----------------------------------------------------------- maintenance

    async def _replicate(self, key: int) -> None:
        """Make sure the REPLICAS nodes closest to `key` all hold it."""
        _, closest = await self.lookup(key)
        block, rec = self.blocks.get(key), self.records.get(key)
        for c in self._targets(key, closest):
            if c.id == self.id:
                continue
            try:
                have = await self.call(c, "has", key=key)
                if block is not None and not have["has"]:
                    await self.call(c, "store", key=key, value=block)
                    self.net.emit("repair", src=self.name, dst=c.name, key=crypto.key_hex(key)[:10])
                if rec is not None and have["seq"] < rec["seq"]:
                    await self.call(c, "store_record", key=key, record=rec)
            except Unreachable:
                pass

    async def maintain(self) -> None:
        """One maintenance tick: probe stale peers, repair, expire mailboxes."""
        if not self.online:
            return
        for c in self.table.stalest(2):
            try:
                await self.call(c, "ping")
            except Unreachable:
                pass
        keys = list(self._repair)[:6]
        self._repair.difference_update(keys)
        held = list(self.blocks) + list(self.records)
        if held and not keys and self._rng.random() < 0.3:
            keys = [self._rng.choice(held)]  # slow background sweep as a safety net
        for key in keys:
            if self.online:
                await self._replicate(key)
        cutoff = time.time() - MAILBOX_TTL
        for rid in list(self.mailbox):
            self.mailbox[rid] = [m for m in self.mailbox[rid] if m[0] > cutoff]
            if not self.mailbox[rid]:
                del self.mailbox[rid]

    @property
    def stored_bytes(self) -> int:
        return sum(len(b) for b in self.blocks.values())
