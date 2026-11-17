"""Command line interface.

`pipernet up` runs the simulation and dashboard.  The other network commands
talk to that running simulation over its local HTTP API; the compression
commands work standalone.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import json
import os
import sys
import urllib.error
import urllib.request
import webbrowser
from pathlib import Path
from urllib.parse import quote, unquote

from . import __version__, bench, middleout

DEFAULT_URL = "http://127.0.0.1:8787"


def fail(msg: str) -> "NoReturn":  # noqa: F821
    print(f"error: {msg}", file=sys.stderr)
    raise SystemExit(1)


# --------------------------------------------------------------- API client


def api(args, method: str, path: str, body: bytes | dict | None = None, raw: bool = False):
    url = args.url.rstrip("/") + path
    headers = {}
    if isinstance(body, dict):
        body, headers["Content-Type"] = json.dumps(body).encode(), "application/json"
    req = urllib.request.Request(url, data=body, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=300) as resp:
            data = resp.read()
            return (data, resp.headers) if raw else json.loads(data)
    except urllib.error.HTTPError as e:
        try:
            fail(json.loads(e.read())["error"])
        except (ValueError, KeyError):
            fail(f"HTTP {e.code} from {url}")
    except (urllib.error.URLError, ConnectionError):
        fail(f"cannot reach a simulation at {args.url}. Start one with: pipernet up")


def _q(**params) -> str:
    parts = [f"{k}={quote(str(v), safe='')}" for k, v in params.items() if v]
    return "?" + "&".join(parts) if parts else ""


def human(n: float) -> str:
    for unit in ("B", "KB", "MB", "GB"):
        if n < 1024 or unit == "GB":
            return f"{n:.0f} {unit}" if unit == "B" else f"{n:.1f} {unit}"
        n /= 1024
    return ""


# ------------------------------------------------------------------ commands


def cmd_up(args) -> None:
    from .server import Server
    from .sim import Simulation

    try:
        lo, hi = (int(x) for x in args.latency.split("-"))
    except ValueError:
        fail("--latency looks like 25-90 (milliseconds, low-high)")
    if not (2 <= args.nodes <= 80):
        fail("--nodes must be between 2 and 80")

    async def main() -> None:
        sim = Simulation(nodes=args.nodes, seed=args.seed, latency_ms=(lo, hi), loss=args.loss)
        await sim.start(demo=not args.no_demo)
        server = Server(sim, port=args.port)
        try:
            await server.start()
        except OSError as e:
            fail(f"cannot listen on ports {args.port} and {args.port + 1}: {e.strerror or e}")
        url = f"http://127.0.0.1:{server.port}"
        print(f"PiperNet is up: {len(sim.nodes)} simulated nodes")
        print(f"Dashboard: {url}")
        print(f"Site gateway: http://127.0.0.1:{server.gateway_port}/site/<name>/")
        if not args.no_demo:
            print(f"Demo site: http://127.0.0.1:{server.gateway_port}/site/welcome/")
        print("Press Ctrl+C to stop.", flush=True)
        if args.open:
            webbrowser.open(url)
        await asyncio.Event().wait()

    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        print("\nPiperNet stopped.")


def cmd_status(args) -> None:
    s = api(args, "GET", "/api/state")
    online = sum(n["online"] for n in s["nodes"])
    h = s["health"]
    print(f"nodes     {online}/{len(s['nodes'])} online")
    print(f"blocks    {h['blocks']} ({h['healthy']} healthy, {h['degraded']} degraded, {h['lost']} lost)")
    print(f"stored    {human(sum(n['bytes'] for n in s['nodes']))} across the network")
    print(f"files     {len(s['files'])}    sites  {len(s['sites'])}")
    print(f"network   {s['net']['latency_ms'][0]}-{s['net']['latency_ms'][1]} ms, {s['net']['loss'] * 100:.0f}% loss, {s['net']['rpcs']} RPCs so far")


def cmd_nodes(args) -> None:
    s = api(args, "GET", "/api/state")
    print(f"{'name':<12}{'state':<9}{'peers':>6}{'blocks':>8}{'stored':>11}  id")
    for n in s["nodes"]:
        state = "online" if n["online"] else "OFFLINE"
        print(f"{n['name']:<12}{state:<9}{len(n['peers']):>6}{n['blocks']:>8}{human(n['bytes']):>11}  {n['id'][:16]}")


def cmd_files(args) -> None:
    s = api(args, "GET", "/api/state")
    print(f"{'id':>3}  {'name':<28}{'size':>10}{'stored':>10}{'chunks':>8}  replicas(min)")
    for f in s["files"]:
        print(f"{f['id']:>3}  {f['name'][:27]:<28}{human(f['size']):>10}{human(f['stored']):>10}{len(f['replicas']) - 1:>8}  {min(f['replicas'])}")


def cmd_power(args) -> None:
    r = api(args, "POST", f"/api/nodes/{quote(args.node)}/{args.cmd}")
    print(f"{r['name']} is now {'online' if r['online'] else 'offline'}")


def cmd_add(args) -> None:
    print("joined:", api(args, "POST", "/api/nodes", {"kind": args.kind})["name"])


def cmd_put(args) -> None:
    path = Path(args.file)
    if not path.is_file():
        fail(f"no such file: {path}")
    r = api(args, "POST", "/api/files" + _q(name=path.name, via=args.via), path.read_bytes())
    ratio = r["size"] / r["stored"] if r["stored"] else 0
    print(f"stored {r['name']} via {r['via']}: {human(r['size'])} -> {human(r['stored'])} ({ratio:.2f}x) in {r['chunks']} chunk(s)")
    print(r["link"])


def cmd_get(args) -> None:
    data, headers = api(args, "POST", "/api/get", {"link": args.link, "via": args.via}, raw=True)
    name = os.path.basename(unquote(headers.get("X-Piper-Name", "download"))) or "download"
    out = Path(args.output or name)
    if out.exists() and not args.force:
        fail(f"{out} already exists (use --force to overwrite, or -o to pick another name)")
    out.write_bytes(data)
    print(f"wrote {out} ({human(len(data))})")


def cmd_msg(args) -> None:
    r = api(args, "POST", "/api/messages", {"from": args.sender, "to": args.to, "text": args.text})
    note = "delivered directly" if r["status"] == "delivered" else "recipient offline; left in a mailbox on its neighbours"
    print(f"{args.sender} -> {r['to']}: {note}")


def cmd_inbox(args) -> None:
    d = api(args, "GET", f"/api/nodes/{quote(args.node)}")
    if not d["inbox"]:
        print(f"{d['name']} has no messages")
    for m in d["inbox"]:
        print(f"[{m['via']}] {m['from']}: {m['text']}")


def cmd_publish(args) -> None:
    root = Path(args.dir)
    if not root.is_dir():
        fail(f"not a directory: {root}")
    content = {
        p.relative_to(root).as_posix(): base64.b64encode(p.read_bytes()).decode()
        for p in sorted(root.rglob("*"))
        if p.is_file()
    }
    if not content:
        fail(f"{root} has no files")
    r = api(args, "POST", "/api/sites" + _q(name=args.name, via=args.via), {"files": content})
    print(f"published '{r['name']}' via {r['via']}: {len(r['files'])} file(s), {human(r['size'])} -> {human(r['stored'])}")
    print(f"browse: {args.url.rstrip('/')}/site/{r['name']}/")


def cmd_resolve(args) -> None:
    print(api(args, "GET", "/api/resolve" + _q(name=args.name))["link"])


def cmd_compress(args) -> None:
    src = Path(args.input)
    if not src.is_file():
        fail(f"no such file: {src}")
    data = src.read_bytes()
    if args.cmd == "compress":
        out, default = middleout.compress(data), src.with_name(src.name + ".mo")
    else:
        try:
            out = middleout.decompress(data)
        except middleout.CorruptData as e:
            fail(f"{src}: {e}")
        default = src.with_suffix("") if src.suffix == ".mo" else src.with_name(src.name + ".out")
    dest = Path(args.output) if args.output else default
    if dest.exists() and not args.force:
        fail(f"{dest} already exists (use --force to overwrite, or -o to pick another name)")
    dest.write_bytes(out)
    print(f"{src} ({human(len(data))}) -> {dest} ({human(len(out))})")


def cmd_bench(args) -> None:
    inputs = []
    for name in args.files:
        p = Path(name)
        if not p.is_file():
            fail(f"no such file: {p}")
        inputs.append((str(p), p.read_bytes()[: bench.BENCH_LIMIT]))
    if not inputs:
        inputs = [(f"sample '{k}' ({v[0]})", bench.sample(k)) for k, v in bench.SAMPLES.items()]
    for label, data in inputs:
        if not data:
            print(f"\n{label}: empty, skipped")
            continue
        print(f"\n{label}")
        print(bench.format_table(bench.run(data), len(data)))


# -------------------------------------------------------------------- parser


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(prog="pipernet", description="A simulated decentralised internet.")
    p.add_argument("--version", action="version", version=f"pipernet {__version__}")
    p.add_argument("--url", default=os.environ.get("PIPERNET_URL", DEFAULT_URL), help="address of a running simulation")
    sub = p.add_subparsers(dest="cmd", required=True, metavar="command")

    s = sub.add_parser("up", help="start the simulation and dashboard")
    s.add_argument("--nodes", type=int, default=24)
    s.add_argument("--port", type=int, default=8787, help="dashboard port; sites are served on port+1")
    s.add_argument("--seed", type=int, default=7, help="same seed, same network")
    s.add_argument("--latency", default="25-90", help="per-hop latency range in ms")
    s.add_argument("--loss", type=float, default=0.0, help="packet loss probability, 0-0.5")
    s.add_argument("--no-demo", action="store_true", help="start with an empty network")
    s.add_argument("--open", action="store_true", help="open the dashboard in a browser")
    s.set_defaults(fn=cmd_up)

    sub.add_parser("status", help="network summary").set_defaults(fn=cmd_status)
    sub.add_parser("nodes", help="list nodes").set_defaults(fn=cmd_nodes)
    sub.add_parser("files", help="list stored files and their replication").set_defaults(fn=cmd_files)
    for name, text in (("kill", "take a node offline"), ("revive", "bring a node back")):
        s = sub.add_parser(name, help=text)
        s.add_argument("node")
        s.set_defaults(fn=cmd_power)
    s = sub.add_parser("add", help="join a new node")
    s.add_argument("--kind", choices=["phone", "fridge", "laptop", "server"])
    s.set_defaults(fn=cmd_add)

    s = sub.add_parser("put", help="store a file; prints its piper:// link")
    s.add_argument("file")
    s.add_argument("--via", help="node to upload through")
    s.set_defaults(fn=cmd_put)
    s = sub.add_parser("get", help="fetch a file by link")
    s.add_argument("link")
    s.add_argument("-o", "--output")
    s.add_argument("--via", help="node to download through")
    s.add_argument("--force", action="store_true")
    s.set_defaults(fn=cmd_get)

    s = sub.add_parser("msg", help="send an encrypted message between nodes")
    s.add_argument("sender", metavar="from")
    s.add_argument("to")
    s.add_argument("text")
    s.set_defaults(fn=cmd_msg)
    s = sub.add_parser("inbox", help="show a node's received messages")
    s.add_argument("node")
    s.set_defaults(fn=cmd_inbox)

    s = sub.add_parser("publish", help="host a folder as a site")
    s.add_argument("dir")
    s.add_argument("--name", required=True)
    s.add_argument("--via")
    s.set_defaults(fn=cmd_publish)
    s = sub.add_parser("resolve", help="look up a site name")
    s.add_argument("name")
    s.set_defaults(fn=cmd_resolve)

    for name, text in (("compress", "middle-out compress a file"), ("decompress", "restore a .mo file")):
        s = sub.add_parser(name, help=text)
        s.add_argument("input")
        s.add_argument("-o", "--output")
        s.add_argument("--force", action="store_true")
        s.set_defaults(fn=cmd_compress)
    s = sub.add_parser("bench", help="benchmark codecs and print Weissman scores")
    s.add_argument("files", nargs="*", help="files to test (default: built-in samples)")
    s.set_defaults(fn=cmd_bench)
    return p


def main(argv: list[str] | None = None) -> None:
    args = build_parser().parse_args(argv)
    args.fn(args)
