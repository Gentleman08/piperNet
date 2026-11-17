"""File storage on top of the DHT.

put:  split -> middle-out compress -> encrypt -> store each block on the
      REPLICAS nodes closest to its hash; then store an encrypted manifest.
link: piper://<manifest block id>#<file key>.  Nodes only ever see ciphertext;
      whoever holds the link can fetch and decrypt.
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import os

from . import crypto, middleout
from .node import Node

CHUNK = 16 * 1024
PARALLEL = 4


class BadLink(ValueError):
    pass


def make_link(key: int, secret: bytes) -> str:
    return f"piper://{crypto.key_hex(key)}#{base64.urlsafe_b64encode(secret).decode().rstrip('=')}"


def parse_link(link: str) -> tuple[int, bytes]:
    try:
        head, frag = link.strip().removeprefix("piper://").split("#")
        secret = base64.urlsafe_b64decode(frag + "=" * (-len(frag) % 4))
        if len(head) != crypto.ID_BYTES * 2 or len(secret) != 32:
            raise ValueError
        return int(head, 16), secret
    except ValueError:
        raise BadLink("not a valid piper:// link") from None


async def _put(node: Node, secret: bytes, raw: bytes, sem: asyncio.Semaphore) -> tuple[int, int]:
    async with sem:
        packed = await asyncio.to_thread(middleout.compress, raw)
        blob = crypto.encrypt_block(secret, packed)
        return await node.put_block(blob), len(blob)


async def _get(node: Node, secret: bytes, key: int, sem: asyncio.Semaphore) -> bytes:
    async with sem:
        blob = await node.get_block(key)
        return await asyncio.to_thread(middleout.decompress, crypto.decrypt_block(secret, blob))


async def put_file(node: Node, name: str, data: bytes, chunk_size: int = CHUNK) -> dict:
    secret = os.urandom(32)
    sem = asyncio.Semaphore(PARALLEL)
    parts = await asyncio.gather(
        *(_put(node, secret, data[i : i + chunk_size], sem) for i in range(0, len(data), chunk_size))
    )
    manifest = {
        "v": 1,
        "name": name,
        "size": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
        "chunks": [crypto.key_hex(k) for k, _ in parts],
    }
    mkey, msize = await _put(node, secret, json.dumps(manifest).encode(), sem)
    return {
        "link": make_link(mkey, secret),
        "name": name,
        "size": len(data),
        "stored": sum(n for _, n in parts) + msize,
        "blocks": [crypto.key_hex(mkey)] + manifest["chunks"],
    }


async def get_file(node: Node, link: str) -> tuple[dict, bytes]:
    mkey, secret = parse_link(link)
    sem = asyncio.Semaphore(PARALLEL)
    try:
        manifest = json.loads(await _get(node, secret, mkey, sem))
        chunks = [int(h, 16) for h in manifest["chunks"]]
    except (ValueError, KeyError, TypeError, middleout.CorruptData):
        raise BadLink("manifest is unreadable") from None
    parts = await asyncio.gather(*(_get(node, secret, k, sem) for k in chunks))
    data = b"".join(parts)
    if hashlib.sha256(data).hexdigest() != manifest.get("sha256"):
        raise crypto.CryptoError("file failed its integrity check")
    return manifest, data
