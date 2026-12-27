# PiperNet

A decentralised internet in a box: peer-to-peer file storage, end-to-end
encrypted messaging and serverless web hosting on a Kademlia DHT, plus a
middle-out compression codec. Everything runs as virtual nodes (phones,
fridges, laptops, servers) inside one Python process, with a live dashboard.

It is a simulation for learning and tinkering, not a real network.

The same program exists three times: Python (`pipernet/`), Go (`go/`) and Rust
(`rust/`). File names match across the three, all serve the same HTTP API and
dashboard, and `tools/crosscheck.py` verifies they agree. Study notes with
interactive labs are in `H:\Projects\learn\index.html`.

## Run it

Needs Python 3.11+ and the `cryptography` package.

```bash
pip install -e .
```

```bash
pipernet up --open
```

Without installing, `python -m pipernet up` from this folder works too.

The dashboard is at http://127.0.0.1:8787. Hosted sites are served from a
second port (8788) so they are a separate web origin from the dashboard.

Things to try in the dashboard:

- **Files**: drop a file in, press *Show on ring* to see which nodes hold its
  chunks, then take those nodes offline and watch the survivors re-replicate.
- **Messages**: take a node offline, message it, bring it back: it collects the
  sealed message from its neighbours' mailboxes.
- **Sites**: open the `welcome` demo site, or publish a folder of your own.
- **Middle-out**: benchmark the codec against zlib, bz2 and lzma.
- **Network**: add nodes, raise latency, add packet loss.

## Command line

`pipernet up` runs the simulation. The other network commands talk to it.

| Command | What it does |
| --- | --- |
| `pipernet up [--nodes 24] [--port 8787] [--seed 7] [--latency 25-90] [--loss 0]` | Start the simulation and dashboard |
| `pipernet status` / `nodes` / `files` | Inspect the network |
| `pipernet kill NODE` / `revive NODE` / `add [--kind phone]` | Change the network |
| `pipernet put FILE [--via NODE]` | Store a file, print its `piper://` link |
| `pipernet get LINK [-o OUT] [--via NODE]` | Fetch a file by link |
| `pipernet msg FROM TO "text"` / `inbox NODE` | Encrypted messaging |
| `pipernet publish DIR --name NAME` / `resolve NAME` | Host a site |
| `pipernet compress FILE` / `decompress FILE.mo` | Middle-out codec, standalone |
| `pipernet bench [FILES...]` | Codec comparison with Weissman scores |

## How it works

**Network** ([network.py](pipernet/network.py), [node.py](pipernet/node.py)).
Each node has a 160-bit id derived from its Ed25519 public key and a Kademlia
routing table (k-buckets, k = 8). Lookups are iterative with 3 parallel
queries. RPCs are function calls wrapped in simulated latency, loss and
timeouts.

**Storage** ([files.py](pipernet/files.py)). A file is cut into 16 KB chunks.
Each chunk is compressed, encrypted with ChaCha20-Poly1305 under a random
per-file key, and stored on the 3 nodes closest to the hash of the ciphertext.
An encrypted manifest lists the chunks. The link `piper://<manifest id>#<key>`
is all you need to fetch the file; storage nodes only ever see ciphertext.

**Self-healing.** Nodes probe their stalest peers every couple of seconds.
When a peer stops answering, a node re-replicates any block that peer was
responsible for. A slow random sweep catches anything that slips through.

**Messaging.** Messages are signed, then sealed to the recipient's X25519 key
(ephemeral ECDH, HKDF, ChaCha20-Poly1305). Online recipients get them
directly; otherwise the ciphertext waits in mailboxes on the recipient's
nearest neighbours.

**Web hosting** ([sites.py](pipernet/sites.py)). A site is an index file
mapping paths to file links. A signed name record in the DHT points a name at
the index. Names are first-come: only the registering key can update them.

**Middle-out** ([middleout.py](pipernet/middleout.py)). Each block is split at
its midpoint; the right half is read forwards and the left half backwards.
An LZ77 pass finds ordinary matches and *mirrored* matches (copy N bytes
walking backwards), then canonical Huffman codes the result. It is pure Python
and greedy, so zlib usually beats it; on data with reverse repeats it wins.
`pipernet bench` reports the Weissman score, with zlib as the reference and
times in microseconds.

## Limits worth knowing

- The simulated transport vouches for who sent an RPC. A real network would
  need authenticated connections (for example, before handing over a mailbox).
- Nothing persists: stopping `pipernet up` wipes the network.
- A published site's link, and so its content, is public to the network.
- Name squatting, Sybil and eclipse attacks are not defended against.
- The codec handles roughly 0.5 to 1 MB/s; uploads are capped at 4 MB in the
  dashboard.

## Go and Rust versions

```bash
go run ./go up
```

```bash
cargo run --release --manifest-path rust/Cargo.toml -- up
```

Every command in the table above works the same way after `go run ./go` or
the Rust binary. The CLI of one version can drive the server of another.
The Go benchmark compares against zlib and LZW, and the Rust one against
zlib only, because their libraries ship different codecs than Python's.

To check that all three agree (codec output, node ids for a given seed, HTTP API):

```bash
go build -o bin/pipernet-go.exe ./go
```

```bash
cargo build --release --manifest-path rust/Cargo.toml
```

```bash
python tools/crosscheck.py
```

### Building the Rust version on Windows

With Rust's GNU toolchain (`x86_64-pc-windows-gnu`), current tokio needs a
64-bit `dlltool`. If the build fails with
`dlltool could not create import library ... Invalid bfd target`, an older
32-bit MinGW is earlier on your PATH. Install a 64-bit MinGW:

```bash
winget install --id BrechtSanders.WinLibs.POSIX.UCRT
```

Then tell Rust to use its `dlltool`, in `%USERPROFILE%\.cargo\config.toml`
(adjust the path to where WinLibs was installed):

```toml
[target.x86_64-pc-windows-gnu]
rustflags = ["-C", "dlltool=C:/Users/<you>/AppData/Local/Microsoft/WinGet/Packages/BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe/mingw64/bin/dlltool.exe"]
```

This setting is used instead of PATH, so it works even when the old MinGW is
on the system PATH. With the MSVC toolchain none of this is needed.

## Tests

```bash
go test ./go
```

```bash
cargo test --manifest-path rust/Cargo.toml
```


```bash
python -m unittest discover -s tests
```
