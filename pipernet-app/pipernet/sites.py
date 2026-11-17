"""Decentralised web hosting.

A site is a set of files stored through `files.put_file` plus an index file
mapping paths to links.  A signed name record in the DHT points a human name
at the index, so `name` -> index link -> file links -> blocks.

Names are first-come: only the key that registered a name can repoint it.
Publishing under a name makes the site's link (and so its content) public.
"""

from __future__ import annotations

import json
import re

from . import files
from .node import Node, NotFound, make_name, name_key

NAME_RE = re.compile(r"^[a-z0-9][a-z0-9-]{0,62}$")


def clean_path(path: str) -> str:
    parts = [p for p in path.replace("\\", "/").split("/") if p not in ("", ".")]
    if any(p == ".." for p in parts):
        raise ValueError("path may not contain '..'")
    return "/".join(parts)


async def publish(node: Node, name: str, content: dict[str, bytes]) -> dict:
    name = name.lower()
    if not NAME_RE.match(name):
        raise ValueError("site names use a-z, 0-9 and '-', up to 63 characters")
    if not content:
        raise ValueError("a site needs at least one file")
    entries, blocks, size, stored = {}, [], 0, 0
    for path, data in content.items():
        info = await files.put_file(node, path, data)
        entries[clean_path(path)] = info["link"]
        blocks += info["blocks"]
        size += info["size"]
        stored += info["stored"]
    index = await files.put_file(node, "site.json", json.dumps({"v": 1, "name": name, "files": entries}).encode())
    await node.put_record(name_key(name), make_name(node.identity, name, index["link"]))
    return {
        "name": name,
        "link": index["link"],
        "files": sorted(entries),
        "size": size,
        "stored": stored + index["stored"],
        "blocks": blocks + index["blocks"],
    }


async def resolve(node: Node, name: str) -> str:
    try:
        return (await node.get_record(name_key(name)))["target"]
    except NotFound:
        raise NotFound(f"no site named '{name}'") from None


async def load_index(node: Node, link: str) -> dict[str, str]:
    _, data = await files.get_file(node, link)
    return json.loads(data)["files"]


async def fetch(node: Node, index: dict[str, str], path: str) -> bytes:
    path = clean_path(path) or "index.html"
    if path not in index and f"{path}/index.html" in index:
        path = f"{path}/index.html"
    if path not in index:
        raise NotFound(f"'{path}' is not part of this site")
    return (await files.get_file(node, index[path]))[1]
