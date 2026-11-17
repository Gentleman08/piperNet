//! Command line interface.
//!
//! `pipernet up` runs the simulation and dashboard.  The other network
//! commands talk to a running simulation (Python, Go or Rust: the HTTP API is
//! the same) and the compression commands work standalone.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::exit;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use clap::{Parser, Subcommand};
use serde_json::{json, Value};

use crate::bench;
use crate::middleout;
use crate::server::{url_encode, Server};
use crate::sim::Simulation;

#[derive(Parser)]
#[command(name = "pipernet", version, about = "PiperNet (Rust): a simulated decentralised internet.")]
struct Cli {
    /// Address of a running simulation
    #[arg(long, global = true, env = "PIPERNET_URL", default_value = "http://127.0.0.1:8787")]
    url: String,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start the simulation and dashboard
    Up {
        #[arg(long, default_value_t = 24)]
        nodes: usize,
        /// Dashboard port; sites are served on port+1
        #[arg(long, default_value_t = 8787)]
        port: u16,
        /// Same seed, same network
        #[arg(long, default_value_t = 7)]
        seed: u64,
        /// Per-hop latency range in ms
        #[arg(long, default_value = "25-90")]
        latency: String,
        /// Packet loss probability, 0-0.5
        #[arg(long, default_value_t = 0.0)]
        loss: f64,
        /// Start with an empty network
        #[arg(long)]
        no_demo: bool,
    },
    /// Network summary
    Status,
    /// List nodes
    Nodes,
    /// List stored files and their replication
    Files,
    /// Take a node offline
    Kill { node: String },
    /// Bring a node back
    Revive { node: String },
    /// Join a new node
    Add {
        #[arg(long)]
        kind: Option<String>,
    },
    /// Store a file; prints its piper:// link
    Put {
        file: PathBuf,
        #[arg(long)]
        via: Option<String>,
    },
    /// Fetch a file by link
    Get {
        link: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long)]
        via: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// Send an encrypted message between nodes
    Msg { from: String, to: String, text: String },
    /// Show a node's received messages
    Inbox { node: String },
    /// Host a folder as a site
    Publish {
        dir: PathBuf,
        #[arg(long)]
        name: String,
        #[arg(long)]
        via: Option<String>,
    },
    /// Look up a site name
    Resolve { name: String },
    /// Middle-out compress a file
    Compress {
        input: PathBuf,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long)]
        force: bool,
    },
    /// Restore a .mo file
    Decompress {
        input: PathBuf,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long)]
        force: bool,
    },
    /// Benchmark codecs and print Weissman scores
    Bench { files: Vec<PathBuf> },
}

/// Print an error and exit.  `-> !` means "this function never returns".
fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("error: {msg}");
    exit(1)
}

fn human(n: usize) -> String {
    let mut n = n as f64;
    for unit in ["B", "KB", "MB"] {
        if n < 1024.0 {
            return if unit == "B" { format!("{n:.0} B") } else { format!("{n:.1} {unit}") };
        }
        n /= 1024.0;
    }
    format!("{n:.1} GB")
}

fn read_file(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|_| fail(format!("no such file: {}", path.display())))
}

fn write_new(path: &Path, data: &[u8], force: bool) {
    if path.exists() && !force {
        fail(format!("{} already exists (use --force to overwrite, or -o to pick another name)", path.display()));
    }
    std::fs::write(path, data).unwrap_or_else(|e| fail(e));
}

// --------------------------------------------------------------- API client

struct Client {
    base: String,
}

impl Client {
    /// Returns the response body and the X-Piper-Name header, if any.
    fn send(&self, method: &str, path: &str, body: Option<(&str, &[u8])>) -> (Vec<u8>, Option<String>) {
        let req = ureq::request(method, &format!("{}{}", self.base.trim_end_matches('/'), path));
        let result = match body {
            Some((ctype, bytes)) => req.set("Content-Type", ctype).send_bytes(bytes),
            None => req.call(),
        };
        let read = |resp: ureq::Response| {
            let mut data = Vec::new();
            let _ = resp.into_reader().read_to_end(&mut data);
            data
        };
        match result {
            Ok(resp) => {
                let name = resp.header("X-Piper-Name").map(str::to_string);
                (read(resp), name)
            }
            Err(ureq::Error::Status(code, resp)) => {
                let detail: Value = serde_json::from_slice(&read(resp)).unwrap_or_default();
                match detail["error"].as_str() {
                    Some(msg) => fail(msg),
                    None => fail(format!("HTTP {code} from {path}")),
                }
            }
            Err(_) => fail(format!("cannot reach a simulation at {}. Start one with: pipernet up", self.base)),
        }
    }

    fn json(&self, method: &str, path: &str, send: Option<Value>) -> Value {
        let body = send.map(|v| v.to_string());
        let (data, _) = self.send(method, path, body.as_ref().map(|b| ("application/json", b.as_bytes())));
        serde_json::from_slice(&data).unwrap_or_else(|_| fail(format!("unexpected reply from {path}")))
    }
}

fn query(pairs: &[(&str, Option<&str>)]) -> String {
    let parts: Vec<String> = pairs
        .iter()
        .filter_map(|(k, v)| v.filter(|v| !v.is_empty()).map(|v| format!("{k}={}", url_encode(v))))
        .collect();
    if parts.is_empty() { String::new() } else { format!("?{}", parts.join("&")) }
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
        match (bytes[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn num(v: &Value) -> usize {
    v.as_u64().unwrap_or(0) as usize
}

// ----------------------------------------------------------------- commands

fn up(nodes: usize, port: u16, seed: u64, latency: &str, loss: f64, no_demo: bool) {
    let range = latency.split_once('-').and_then(|(lo, hi)| Some((lo.parse::<u64>().ok()?, hi.parse::<u64>().ok()?)));
    let Some((lo, hi)) = range.filter(|(lo, hi)| lo <= hi) else {
        fail("--latency looks like 25-90 (milliseconds, low-high)")
    };
    if !(2..=80).contains(&nodes) {
        fail("--nodes must be between 2 and 80");
    }
    if !(0.0..=0.5).contains(&loss) {
        fail("--loss must be between 0 and 0.5");
    }
    // `main` is an ordinary function, so we start the async runtime by hand
    // and block on one big future.  (`#[tokio::main]` is shorthand for this.)
    let runtime = tokio::runtime::Runtime::new().unwrap_or_else(|e| fail(e));
    runtime.block_on(async {
        let sim = Simulation::new(nodes, seed, lo, hi, loss);
        sim.start(!no_demo, true).await.unwrap_or_else(|e| fail(e));
        let server = Server::start(sim.clone(), port, port.wrapping_add(1))
            .await
            .unwrap_or_else(|e| fail(format!("cannot listen on ports {port} and {}: {e}", port.wrapping_add(1))));
        println!("PiperNet (Rust) is up: {nodes} simulated nodes");
        println!("Dashboard: http://127.0.0.1:{}", server.port);
        println!("Site gateway: http://127.0.0.1:{}/site/<name>/", server.gateway_port);
        if !no_demo {
            println!("Demo site: http://127.0.0.1:{}/site/welcome/", server.gateway_port);
        }
        println!("Press Ctrl+C to stop.");
        let _ = tokio::signal::ctrl_c().await; // wait here until Ctrl+C
        server.stop();
        sim.stop();
        println!("\nPiperNet stopped.");
    });
}

fn status(c: &Client) {
    let s = c.json("GET", "/api/state", None);
    let nodes = s["nodes"].as_array().cloned().unwrap_or_default();
    let online = nodes.iter().filter(|n| n["online"] == true).count();
    let stored: usize = nodes.iter().map(|n| num(&n["bytes"])).sum();
    let h = &s["health"];
    println!("nodes     {online}/{} online", nodes.len());
    println!("blocks    {} ({} healthy, {} degraded, {} lost)", h["blocks"], h["healthy"], h["degraded"], h["lost"]);
    println!("stored    {} across the network", human(stored));
    println!("files     {}    sites  {}", s["files"].as_array().map_or(0, Vec::len), s["sites"].as_array().map_or(0, Vec::len));
    let net = &s["net"];
    println!(
        "network   {}-{} ms, {:.0}% loss, {} RPCs so far",
        net["latency_ms"][0], net["latency_ms"][1], net["loss"].as_f64().unwrap_or(0.0) * 100.0, net["rpcs"]
    );
}

fn list_nodes(c: &Client) {
    let s = c.json("GET", "/api/state", None);
    println!("{:<12}{:<9}{:>6}{:>8}{:>11}  id", "name", "state", "peers", "blocks", "stored");
    for n in s["nodes"].as_array().into_iter().flatten() {
        let state = if n["online"] == true { "online" } else { "OFFLINE" };
        println!(
            "{:<12}{:<9}{:>6}{:>8}{:>11}  {}",
            n["name"].as_str().unwrap_or(""), state, n["peers"].as_array().map_or(0, Vec::len),
            n["blocks"], human(num(&n["bytes"])), &n["id"].as_str().unwrap_or("")[..16]
        );
    }
}

fn list_files(c: &Client) {
    let s = c.json("GET", "/api/state", None);
    println!("{:>3}  {:<28}{:>10}{:>10}{:>8}  replicas(min)", "id", "name", "size", "stored", "chunks");
    for f in s["files"].as_array().into_iter().flatten() {
        let reps: Vec<usize> = f["replicas"].as_array().into_iter().flatten().map(num).collect();
        let name: String = f["name"].as_str().unwrap_or("").chars().take(27).collect();
        println!(
            "{:>3}  {:<28}{:>10}{:>10}{:>8}  {}",
            f["id"], name, human(num(&f["size"])), human(num(&f["stored"])),
            reps.len().saturating_sub(1), reps.iter().min().unwrap_or(&0)
        );
    }
}

fn power(c: &Client, node: &str, action: &str) {
    let r = c.json("POST", &format!("/api/nodes/{}/{action}", url_encode(node)), None);
    println!("{} is now {}", r["name"].as_str().unwrap_or(node), if r["online"] == true { "online" } else { "offline" });
}

fn publish(c: &Client, dir: &Path, name: &str, via: Option<&str>) {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                walk(root, &path, out)?;
            } else {
                let rel = path.strip_prefix(root).expect("walked paths start with root");
                let rel: Vec<String> = rel.iter().map(|p| p.to_string_lossy().into_owned()).collect();
                out.insert(rel.join("/"), STANDARD.encode(std::fs::read(&path)?));
            }
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    if walk(dir, dir, &mut files).is_err() || files.is_empty() {
        fail(format!("{} is not a folder with files in it", dir.display()));
    }
    let r = c.json("POST", &format!("/api/sites{}", query(&[("name", Some(name)), ("via", via)])), Some(json!({ "files": files })));
    println!(
        "published '{}' via {}: {} file(s), {} -> {}",
        r["name"].as_str().unwrap_or(""), r["via"].as_str().unwrap_or(""),
        r["files"].as_array().map_or(0, Vec::len), human(num(&r["size"])), human(num(&r["stored"]))
    );
    println!("browse: {}/site/{}/", c.base.trim_end_matches('/'), r["name"].as_str().unwrap_or(""));
}

fn codec(input: &Path, output: Option<PathBuf>, force: bool, compress: bool) {
    let data = read_file(input);
    let (out, default) = if compress {
        (middleout::compress(&data), PathBuf::from(format!("{}.mo", input.display())))
    } else {
        let out = middleout::decompress(&data).unwrap_or_else(|_| fail(format!("{}: corrupt middle-out data", input.display())));
        let name = input.display().to_string();
        let default = name.strip_suffix(".mo").map_or_else(|| format!("{name}.out"), str::to_string);
        (out, PathBuf::from(default))
    };
    let dest = output.unwrap_or(default);
    write_new(&dest, &out, force);
    println!("{} ({}) -> {} ({})", input.display(), human(data.len()), dest.display(), human(out.len()));
}

fn run_bench(files: &[PathBuf]) {
    let mut inputs: Vec<(String, Vec<u8>)> = files
        .iter()
        .map(|p| {
            let mut data = read_file(p);
            data.truncate(bench::BENCH_LIMIT);
            (p.display().to_string(), data)
        })
        .collect();
    if inputs.is_empty() {
        for (id, label) in bench::SAMPLES {
            let (data, _) = bench::sample(id, 64 * 1024).expect("built-in sample");
            inputs.push((format!("sample '{id}' ({label})"), data));
        }
    }
    for (label, data) in inputs {
        if data.is_empty() {
            println!("\n{label}: empty, skipped");
        } else {
            println!("\n{label}\n{}", bench::format_table(&bench::run(&data), data.len()));
        }
    }
}

pub fn run() {
    let cli = Cli::parse();
    let c = Client { base: cli.url };
    match cli.cmd {
        Cmd::Up { nodes, port, seed, latency, loss, no_demo } => up(nodes, port, seed, &latency, loss, no_demo),
        Cmd::Status => status(&c),
        Cmd::Nodes => list_nodes(&c),
        Cmd::Files => list_files(&c),
        Cmd::Kill { node } => power(&c, &node, "kill"),
        Cmd::Revive { node } => power(&c, &node, "revive"),
        Cmd::Add { kind } => {
            let r = c.json("POST", "/api/nodes", Some(json!({ "kind": kind })));
            println!("joined: {}", r["name"].as_str().unwrap_or("?"));
        }
        Cmd::Put { file, via } => {
            let data = read_file(&file);
            let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let path = format!("/api/files{}", query(&[("name", Some(&name)), ("via", via.as_deref())]));
            let (body, _) = c.send("POST", &path, Some(("application/octet-stream", &data)));
            let r: Value = serde_json::from_slice(&body).unwrap_or_default();
            let (size, stored) = (num(&r["size"]), num(&r["stored"]));
            println!(
                "stored {} via {}: {} -> {} ({:.2}x) in {} chunk(s)",
                r["name"].as_str().unwrap_or(""), r["via"].as_str().unwrap_or(""),
                human(size), human(stored), size as f64 / stored.max(1) as f64, r["chunks"]
            );
            println!("{}", r["link"].as_str().unwrap_or(""));
        }
        Cmd::Get { link, output, via, force } => {
            let body = json!({"link": link, "via": via}).to_string();
            let (data, name) = c.send("POST", "/api/get", Some(("application/json", body.as_bytes())));
            let name = url_decode(&name.unwrap_or_default());
            let leaf = name.rsplit(['/', '\\']).next().filter(|n| !n.is_empty()).unwrap_or("download");
            let out = output.unwrap_or_else(|| PathBuf::from(leaf));
            write_new(&out, &data, force);
            println!("wrote {} ({})", out.display(), human(data.len()));
        }
        Cmd::Msg { from, to, text } => {
            let r = c.json("POST", "/api/messages", Some(json!({"from": from, "to": to, "text": text})));
            let note = if r["status"] == "delivered" { "delivered directly" } else { "recipient offline; left in a mailbox on its neighbours" };
            println!("{from} -> {}: {note}", r["to"].as_str().unwrap_or(&to));
        }
        Cmd::Inbox { node } => {
            let d = c.json("GET", &format!("/api/nodes/{}", url_encode(&node)), None);
            let inbox = d["inbox"].as_array().cloned().unwrap_or_default();
            if inbox.is_empty() {
                println!("{node} has no messages");
            }
            for m in inbox {
                println!("[{}] {}: {}", m["via"].as_str().unwrap_or(""), m["from"].as_str().unwrap_or(""), m["text"].as_str().unwrap_or(""));
            }
        }
        Cmd::Publish { dir, name, via } => publish(&c, &dir, &name, via.as_deref()),
        Cmd::Resolve { name } => {
            let r = c.json("GET", &format!("/api/resolve{}", query(&[("name", Some(&name))])), None);
            println!("{}", r["link"].as_str().unwrap_or(""));
        }
        Cmd::Compress { input, output, force } => codec(&input, output, force, true),
        Cmd::Decompress { input, output, force } => codec(&input, output, force, false),
        Cmd::Bench { files } => run_bench(&files),
    }
}
