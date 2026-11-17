//! Compression benchmark and Weissman score.
//!
//!     W = alpha * (r / r_ref) * (log T_ref / log T)
//!
//! r is the compression ratio and T the time to compress; the reference codec
//! is zlib level 6.  Times are in microseconds so the logarithms stay
//! positive.  A score above 1.0 beats the reference.

use std::io::{Read, Write};
use std::time::Instant;

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::middleout;

pub const BENCH_LIMIT: usize = 256 * 1024;
pub const REFERENCE: &str = "zlib";

type Pack = fn(&[u8]) -> Vec<u8>;
type Unpack = fn(&[u8]) -> Option<Vec<u8>>;

fn zlib(level: u32, data: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(level));
    enc.write_all(data).expect("writing to memory cannot fail");
    enc.finish().expect("writing to memory cannot fail")
}

fn unzlib(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    ZlibDecoder::new(data).read_to_end(&mut out).ok()?;
    Some(out)
}

pub const CODECS: [(&str, Pack, Unpack); 3] = [
    ("middle-out", middleout::compress, |d| middleout::decompress(d).ok()),
    ("zlib", |d| zlib(6, d), unzlib),
    ("zlib-best", |d| zlib(9, d), unzlib),
];

#[derive(Serialize, Deserialize, Clone)]
pub struct Row {
    pub codec: String,
    pub size: usize,
    pub ratio: f64,
    pub compress_s: f64,
    pub decompress_s: f64,
    pub ok: bool,
    pub weissman: f64,
}

pub fn weissman(ratio: f64, secs: f64, ref_ratio: f64, ref_secs: f64) -> f64 {
    let t = (secs * 1e6).max(2.0);
    let t_ref = (ref_secs * 1e6).max(2.0);
    ratio / ref_ratio * (t_ref.ln() / t.ln())
}

pub fn run(data: &[u8]) -> Vec<Row> {
    let mut rows: Vec<Row> = CODECS
        .iter()
        .map(|(name, pack, unpack)| {
            let t0 = Instant::now();
            let packed = pack(data);
            let t1 = Instant::now();
            let ok = unpack(&packed).as_deref() == Some(data);
            Row {
                codec: name.to_string(),
                size: packed.len(),
                ratio: data.len() as f64 / packed.len().max(1) as f64,
                compress_s: (t1 - t0).as_secs_f64(),
                decompress_s: t1.elapsed().as_secs_f64(),
                ok,
                weissman: 0.0,
            }
        })
        .collect();
    let reference = rows.iter().find(|r| r.codec == REFERENCE).expect("reference codec is in the list").clone();
    for r in &mut rows {
        r.weissman = weissman(r.ratio, r.compress_s, reference.ratio, reference.compress_s);
    }
    rows
}

// ------------------------------------------------------------------ samples

const WORDS: &str = "the network is the computer and every device a node data moves from peer to peer \
    without a centre compress encrypt scatter and reassemble storage is shared trust is \
    math latency is the enemy middle out beats top down and bottom up a new internet \
    decentralised resilient private owned by the people who use it";

/// This program's own source, baked in at compile time.
const SOURCE: &[&str] = &[
    include_str!("bench.rs"),
    include_str!("cli.rs"),
    include_str!("crypto.rs"),
    include_str!("files.rs"),
    include_str!("middleout.rs"),
    include_str!("network.rs"),
    include_str!("node.rs"),
    include_str!("server.rs"),
    include_str!("sim.rs"),
];

pub const SAMPLES: [(&str, &str); 5] = [
    ("text", "English-like prose"),
    ("logs", "JSON log lines"),
    ("source", "PiperNet's own source code"),
    ("dna", "Sequence with reverse repeats"),
    ("random", "Random bytes (incompressible)"),
];

pub fn sample(id: &str, size: usize) -> Option<(Vec<u8>, &'static str)> {
    let label = SAMPLES.iter().find(|(name, _)| *name == id)?.1;
    let mut rng = StdRng::seed_from_u64(1234);
    let mut out: Vec<u8> = Vec::new();
    match id {
        "text" => {
            let words: Vec<&str> = WORDS.split_whitespace().collect();
            while out.len() < size {
                let line: Vec<&str> = (0..rng.gen_range(6..=14)).map(|_| words[rng.gen_range(0..words.len())]).collect();
                let line = line.join(" ");
                out.extend(line[..1].to_uppercase().bytes());
                out.extend(line[1..].bytes());
                out.extend(b". ");
            }
        }
        "logs" => {
            let mut ts: u64 = 1_700_000_000;
            while out.len() < size {
                ts += rng.gen_range(0..4);
                let rpc = ["find_node", "store", "find_value", "ping"][rng.gen_range(0..4)];
                let line = json!({
                    "ts": ts, "node": format!("fridge-{:02}", rng.gen_range(1..=12)), "rpc": rpc,
                    "ms": rng.gen_range(18..=140), "ok": rng.gen::<f64>() > 0.04,
                });
                out.extend(line.to_string().bytes());
                out.push(b'\n');
            }
        }
        "source" => out = SOURCE.concat().into_bytes(),
        "dna" => {
            while out.len() < size {
                let seg: Vec<u8> = (0..rng.gen_range(40..=400)).map(|_| b"ACGT"[rng.gen_range(0..4)]).collect();
                out.extend(&seg);
                if rng.gen::<f64>() < 0.6 {
                    out.extend(seg.iter().rev());
                }
            }
        }
        _ => {
            out.resize(size, 0);
            rng.fill(out.as_mut_slice());
        }
    }
    out.truncate(size);
    Some((out, label))
}

pub fn format_table(rows: &[Row], original: usize) -> String {
    let mut s = format!("{:<12}{:>10}{:>8}{:>10}{:>11}{:>10}\n", "codec", "bytes", "ratio", "comp ms", "decomp ms", "Weissman");
    for r in rows {
        s += &format!(
            "{:<12}{:>10}{:>8.2}{:>10.1}{:>11.1}{:>10.3}\n",
            r.codec, r.size, r.ratio, r.compress_s * 1e3, r.decompress_s * 1e3, r.weissman
        );
    }
    s + &format!("original: {original} bytes; reference codec: {REFERENCE}")
}
