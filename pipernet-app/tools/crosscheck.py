"""Check that the Python, Go and Rust versions agree with each other.

Run from the repository root, after building the Go and Rust binaries:

    go build -o bin/pipernet-go.exe ./go
    cargo build --release --manifest-path rust/Cargo.toml
    python tools/crosscheck.py

It checks three things:
1. A file compressed by any implementation decompresses in the other two.
2. With the same seed, all three build a network with identical node ids.
3. All three serve the same HTTP API (a file stored and fetched over HTTP).
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))
from pipernet import bench  # noqa: E402

EXE = ".exe" if sys.platform == "win32" else ""
IMPLS = {
    "python": [sys.executable, "-m", "pipernet"],
    "go": [str(ROOT / "bin" / f"pipernet-go{EXE}")],
    "rust": [str(ROOT / "rust" / "target" / "release" / f"pipernet{EXE}")],
}
failures = 0


def check(ok: bool, what: str) -> None:
    global failures
    failures += not ok
    print(f"  {'ok  ' if ok else 'FAIL'} {what}")


def run(impl: str, *args: str) -> None:
    subprocess.run(IMPLS[impl] + list(args), cwd=ROOT, check=True, capture_output=True)


def codec_interop(tmp: Path) -> None:
    print("1. codec interop: compress with one, decompress with another")
    for sample in ("text", "dna", "random"):
        raw = tmp / f"{sample}.bin"
        raw.write_bytes(bench.sample(sample, 50_000))
        for packer in IMPLS:
            packed = tmp / f"{sample}.{packer}.mo"
            run(packer, "compress", str(raw), "-o", str(packed), "--force")
            for unpacker in IMPLS:
                out = tmp / f"{sample}.{packer}.{unpacker}.out"
                run(unpacker, "decompress", str(packed), "-o", str(out), "--force")
                check(out.read_bytes() == raw.read_bytes(), f"{sample}: {packer} -> {unpacker} ({packed.stat().st_size} bytes)")


def fetch(url: str, data: bytes | None = None) -> bytes:
    with urllib.request.urlopen(urllib.request.Request(url, data=data), timeout=30) as resp:
        return resp.read()


def servers() -> None:
    print("2 + 3. same seed -> same network, and the same HTTP API")
    ids: dict[str, list] = {}
    payload = bench.sample("logs", 40_000)
    for n, impl in enumerate(IMPLS):
        port = 18800 + n * 10
        base = f"http://127.0.0.1:{port}"
        proc = subprocess.Popen(
            IMPLS[impl] + ["up", "--port", str(port), "--seed", "7", "--nodes", "12", "--latency", "0-0"],
            cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            for _ in range(100):
                try:
                    state = json.loads(fetch(base + "/api/state"))
                    break
                except OSError:
                    time.sleep(0.1)
            else:
                check(False, f"{impl}: server did not start")
                continue
            ids[impl] = [(node["name"], node["id"]) for node in state["nodes"]]
            info = json.loads(fetch(base + "/api/files?name=logs.json", payload))
            back = fetch(f"{base}/api/files/{info['id']}/download")
            check(back == payload, f"{impl}: stored {info['size']} bytes as {info['stored']}, fetched back intact")
            page = fetch(f"http://127.0.0.1:{port + 1}/site/welcome/")
            check(b"no server" in page, f"{impl}: demo site served from the gateway port")
        finally:
            proc.terminate()
            proc.wait()
    reference = ids.get("python")
    for impl, got in ids.items():
        check(got == reference, f"{impl}: {len(got)} node names and ids match Python (first: {got[0][0]} {got[0][1][:12]}...)")


def main() -> None:
    missing = [impl for impl, cmd in IMPLS.items() if impl != "python" and not Path(cmd[0]).exists()]
    if missing:
        sys.exit(f"build these first (see the top of this file): {', '.join(missing)}")
    with tempfile.TemporaryDirectory() as tmp:
        codec_interop(Path(tmp))
    servers()
    print("\nall implementations agree" if not failures else f"\n{failures} check(s) FAILED")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
