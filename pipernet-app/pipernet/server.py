"""Local HTTP server: dashboard, JSON API, live event stream and site gateway.

A deliberately small HTTP/1.1 implementation on asyncio streams so the project
needs no web framework.  It binds to loopback only.

Two ports are opened.  The dashboard and API live on one; hosted sites are
served from the other, so a hosted page is a different web origin and cannot
read or drive the API.
"""

from __future__ import annotations

import asyncio
import base64
import binascii
import json
import mimetypes
import re
from pathlib import Path
from urllib.parse import parse_qs, quote, unquote, urlsplit

from . import bench, crypto, sites
from .network import Unreachable
from .node import NotFound
from .sim import Simulation

WEB = Path(__file__).parent / "web"
MAX_BODY = 32 * 1024 * 1024
LOCAL_HOSTS = {"127.0.0.1", "localhost", "[::1]"}
REASONS = {200: "OK", 302: "Found", 400: "Bad Request", 403: "Forbidden", 404: "Not Found",
           413: "Payload Too Large", 422: "Unprocessable Content", 500: "Internal Server Error",
           503: "Service Unavailable"}


class HttpError(Exception):
    def __init__(self, status: int, message: str) -> None:
        super().__init__(message)
        self.status = status


class Response:
    def __init__(self, body: bytes = b"", status: int = 200, ctype: str = "application/json", headers: dict | None = None):
        self.body, self.status, self.ctype, self.headers = body, status, ctype, headers or {}


def as_json(obj, status: int = 200) -> Response:
    return Response(json.dumps(obj).encode(), status)


class Request:
    def __init__(self, method: str, target: str, headers: dict[str, str], body: bytes) -> None:
        self.method, self.headers, self.body = method, headers, body
        url = urlsplit(target)
        self.path = unquote(url.path)
        self.query = {k: v[-1] for k, v in parse_qs(url.query).items()}

    def json(self) -> dict:
        try:
            data = json.loads(self.body or b"{}")
        except ValueError:
            raise HttpError(400, "body is not valid JSON") from None
        if not isinstance(data, dict):
            raise HttpError(400, "expected a JSON object")
        return data


class Server:
    def __init__(self, sim: Simulation, host: str = "127.0.0.1", port: int = 8787, gateway_port: int | None = None) -> None:
        self.sim, self.host, self.port = sim, host, port
        self.gateway_port = gateway_port if gateway_port is not None else (port + 1 if port else 0)
        self._servers: list[asyncio.Server] = []
        self.routes = [
            ("GET", r"/", self.index),
            ("GET", r"/api/state", self.state),
            ("GET", r"/api/log", self.log),
            ("GET", r"/api/messages", self.messages),
            ("POST", r"/api/messages", self.send_message),
            ("POST", r"/api/nodes", self.add_node),
            ("GET", r"/api/nodes/([\w-]+)", self.node_detail),
            ("POST", r"/api/nodes/([\w-]+)/(kill|revive)", self.node_power),
            ("POST", r"/api/files", self.put_file),
            ("GET", r"/api/files/(\d+)/download", self.download),
            ("GET", r"/api/files/(\d+)/link", self.file_link),
            ("POST", r"/api/get", self.get_by_link),
            ("POST", r"/api/sites", self.publish),
            ("GET", r"/api/resolve", self.resolve),
            ("GET", r"/api/samples", self.samples),
            ("POST", r"/api/bench", self.bench),
            ("POST", r"/api/config", self.config),
            ("GET", r"/site/([a-z0-9-]+)(/.*)?", self.to_gateway),
        ]
        self.gateway_routes = [("GET", r"/site/([a-z0-9-]+)(/.*)?", self.gateway)]

    async def start(self) -> None:
        main = await asyncio.start_server(lambda r, w: self._conn(r, w, self.routes), self.host, self.port)
        self._servers.append(main)
        self.port = main.sockets[0].getsockname()[1]
        gate = await asyncio.start_server(lambda r, w: self._conn(r, w, self.gateway_routes), self.host, self.gateway_port)
        self._servers.append(gate)
        self.gateway_port = self.sim.gateway_port = gate.sockets[0].getsockname()[1]

    async def stop(self) -> None:
        for srv in self._servers:
            srv.close()
        self._servers.clear()

    # -------------------------------------------------------------- plumbing

    async def _read(self, reader: asyncio.StreamReader) -> Request:
        line = (await reader.readline()).decode("latin-1").split()
        if len(line) != 3:
            raise HttpError(400, "malformed request line")
        headers: dict[str, str] = {}
        while True:
            raw = await reader.readline()
            if raw in (b"\r\n", b"\n", b""):
                break
            if len(headers) > 100:
                raise HttpError(400, "too many headers")
            key, _, value = raw.decode("latin-1").partition(":")
            headers[key.strip().lower()] = value.strip()
        try:
            length = int(headers.get("content-length", "0"))
        except ValueError:
            raise HttpError(400, "bad Content-Length") from None
        if length < 0 or length > MAX_BODY:
            raise HttpError(413, "request body too large")
        return Request(line[0], line[1], headers, await reader.readexactly(length) if length else b"")

    def _guard(self, req: Request) -> None:
        """Only accept requests addressed to loopback, and no cross-site writes."""
        host = req.headers.get("host", "")
        if host.rsplit(":", 1)[0] not in LOCAL_HOSTS:
            raise HttpError(403, "this server only answers on localhost")
        origin = req.headers.get("origin")
        if req.method != "GET" and origin is not None and origin != f"http://{host}":
            raise HttpError(403, "cross-origin requests are not allowed")

    async def _conn(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter, routes: list) -> None:
        try:
            try:
                req = await self._read(reader)
                self._guard(req)
                if routes is self.routes and req.method == "GET" and req.path == "/api/events":
                    await self._events(writer)
                    return
                resp = await self._dispatch(req, routes)
            except HttpError as e:
                resp = as_json({"error": str(e)}, e.status)
            except (LookupError, NotFound) as e:
                resp = as_json({"error": str(e)}, 404)
            except PermissionError as e:
                resp = as_json({"error": str(e)}, 403)
            except crypto.CryptoError as e:
                resp = as_json({"error": str(e)}, 422)
            except Unreachable as e:
                resp = as_json({"error": f"network unreachable: {e}"}, 503)
            except ValueError as e:
                resp = as_json({"error": str(e)}, 400)
            except (asyncio.IncompleteReadError, ConnectionError):
                return
            except Exception as e:  # report unexpected failures instead of hanging the client
                resp = as_json({"error": f"internal error: {e!r}"}, 500)
            head = [
                f"HTTP/1.1 {resp.status} {REASONS.get(resp.status, 'OK')}",
                f"Content-Type: {resp.ctype}",
                f"Content-Length: {len(resp.body)}",
                "Connection: close",
                "Cache-Control: no-store",
                "X-Content-Type-Options: nosniff",
            ] + [f"{k}: {v}" for k, v in resp.headers.items()]
            writer.write(("\r\n".join(head) + "\r\n\r\n").encode("latin-1") + resp.body)
            await writer.drain()
        except ConnectionError:
            pass
        finally:
            writer.close()

    async def _dispatch(self, req: Request, routes: list) -> Response:
        for method, pattern, handler in routes:
            m = re.fullmatch(pattern, req.path)
            if m and method == req.method:
                return await handler(req, *m.groups())
        raise HttpError(404, f"no route for {req.method} {req.path}")

    async def _events(self, writer: asyncio.StreamWriter) -> None:
        """Server-sent events: batched network events plus a state snapshot each second."""
        q = self.sim.subscribe()
        writer.write(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")
        try:
            tick = 0
            while True:
                events, rpcs = [], 0
                while not q.empty():
                    ev = q.get_nowait()
                    if ev["t"] == "rpc":
                        rpcs += 1
                        if rpcs > 120:
                            continue  # drawing more than this per frame is just noise
                    events.append(ev)
                msg: dict = {"events": events, "rpcs": rpcs}
                if tick % 10 == 0:
                    msg["state"] = self.sim.snapshot()
                tick += 1
                writer.write(b"data: " + json.dumps(msg).encode() + b"\n\n")
                await writer.drain()
                await asyncio.sleep(0.1)
        except (ConnectionError, asyncio.CancelledError):
            pass
        finally:
            self.sim.unsubscribe(q)

    # -------------------------------------------------------------- handlers

    async def index(self, req: Request) -> Response:
        return Response((WEB / "index.html").read_bytes(), ctype="text/html; charset=utf-8")

    async def state(self, req: Request) -> Response:
        return as_json(self.sim.snapshot())

    async def log(self, req: Request) -> Response:
        return as_json(list(self.sim.log))

    async def messages(self, req: Request) -> Response:
        return as_json(self.sim.messages())

    async def send_message(self, req: Request) -> Response:
        p = req.json()
        text = str(p.get("text", "")).strip()
        if not text or len(text) > 2000:
            raise HttpError(400, "message text must be 1-2000 characters")
        return as_json(await self.sim.send(str(p.get("from", "")), str(p.get("to", "")), text))

    async def add_node(self, req: Request) -> Response:
        if len(self.sim.nodes) >= 80:
            raise HttpError(400, "the simulation is capped at 80 nodes")
        node = await self.sim.add_node(req.json().get("kind"))
        return as_json({"name": node.name})

    async def node_detail(self, req: Request, name: str) -> Response:
        n = self.sim.node(name)
        return as_json(
            {
                "name": n.name,
                "kind": n.kind,
                "id": crypto.key_hex(n.id),
                "online": n.online,
                "peers": sorted(c.name for c in n.table.all()),
                "blocks": len(n.blocks),
                "bytes": n.stored_bytes,
                "inbox": n.inbox[-50:],
                "sent": n.sent[-50:],
            }
        )

    async def node_power(self, req: Request, name: str, action: str) -> Response:
        if action == "kill":
            self.sim.kill(name)
        else:
            await self.sim.revive(name)
        return as_json({"name": name, "online": self.sim.node(name).online})

    async def put_file(self, req: Request) -> Response:
        name = req.query.get("name", "").strip() or "untitled"
        entry = await self.sim.put_file(name[:200], req.body, req.query.get("via"))
        return as_json({k: entry[k] for k in ("id", "link", "name", "size", "stored", "via")} | {"chunks": len(entry["blocks"]) - 1})

    def _file_response(self, name: str, data: bytes) -> Response:
        safe = re.sub(r"[^A-Za-z0-9._-]", "_", name.rsplit("/", 1)[-1]) or "file"
        return Response(
            data,
            ctype="application/octet-stream",
            headers={
                "Content-Disposition": f"attachment; filename=\"{safe}\"; filename*=UTF-8''{quote(name.rsplit('/', 1)[-1])}",
                "X-Piper-Name": quote(name),
            },
        )

    async def download(self, req: Request, file_id: str) -> Response:
        manifest, data = await self.sim.get_file(self.sim.file(int(file_id))["link"], req.query.get("via"))
        return self._file_response(manifest["name"], data)

    async def file_link(self, req: Request, file_id: str) -> Response:
        return as_json({"link": self.sim.file(int(file_id))["link"]})

    async def get_by_link(self, req: Request) -> Response:
        p = req.json()
        manifest, data = await self.sim.get_file(str(p.get("link", "")), p.get("via"))
        return self._file_response(str(manifest.get("name", "file")), data)

    async def publish(self, req: Request) -> Response:
        p = req.json()
        raw = p.get("files")
        if not isinstance(raw, dict):
            raise HttpError(400, "expected {'files': {path: base64}}")
        try:
            content = {str(path): base64.b64decode(data, validate=True) for path, data in raw.items()}
        except (binascii.Error, TypeError, ValueError):
            raise HttpError(400, "file contents must be base64") from None
        info = await self.sim.publish(str(req.query.get("name", "")), content, req.query.get("via"))
        return as_json({k: info[k] for k in ("name", "link", "files", "size", "stored", "via")})

    async def resolve(self, req: Request) -> Response:
        name = req.query.get("name", "")
        return as_json({"name": name, "link": await sites.resolve(self.sim.pick(req.query.get("via")), name)})

    async def samples(self, req: Request) -> Response:
        return as_json([{"id": k, "label": v[0]} for k, v in bench.SAMPLES.items()])

    async def bench(self, req: Request) -> Response:
        name = req.query.get("sample")
        if name:
            if name not in bench.SAMPLES:
                raise HttpError(404, f"no sample named '{name}'")
            data, label = bench.sample(name), bench.SAMPLES[name][0]
        else:
            data, label = req.body[: bench.BENCH_LIMIT], req.query.get("name", "upload")
        if not data:
            raise HttpError(400, "nothing to benchmark")
        rows = await asyncio.to_thread(bench.run, data)
        return as_json({"label": label, "size": len(data), "truncated": len(req.body) > len(data) and not name, "rows": rows})

    async def config(self, req: Request) -> Response:
        p = req.json()
        if "latency_ms" in p:
            try:
                lo, hi = (int(x) for x in p["latency_ms"])
            except (TypeError, ValueError):
                raise HttpError(400, "latency_ms must be [low, high]") from None
            if not 0 <= lo <= hi <= 2000:
                raise HttpError(400, "latency must satisfy 0 <= low <= high <= 2000")
            self.sim.net.latency_ms = (lo, hi)
        if "loss" in p:
            try:
                loss = float(p["loss"])
            except (TypeError, ValueError):
                raise HttpError(400, "loss must be a number") from None
            if not 0 <= loss <= 0.5:
                raise HttpError(400, "loss must be between 0 and 0.5")
            self.sim.net.loss = loss
        return as_json({"latency_ms": list(self.sim.net.latency_ms), "loss": self.sim.net.loss})

    async def to_gateway(self, req: Request, name: str, path: str | None) -> Response:
        """Sites are not served from the API's origin; send the browser to the gateway port."""
        host = req.headers["host"].rsplit(":", 1)[0]
        return Response(status=302, headers={"Location": f"http://{host}:{self.gateway_port}/site/{name}{quote(path or '/')}"})

    async def gateway(self, req: Request, name: str, path: str | None) -> Response:
        if path is None:
            return Response(status=302, headers={"Location": f"/site/{name}/"})
        data = await self.sim.site_file(name, path, req.query.get("via"))
        leaf = path.rstrip("/").rsplit("/", 1)[-1]
        ctype = mimetypes.guess_type(leaf)[0] if "." in leaf else "text/html"
        if ctype and (ctype.startswith("text/") or ctype in ("application/javascript", "application/json")):
            ctype += "; charset=utf-8"
        return Response(data, ctype=ctype or "application/octet-stream")
