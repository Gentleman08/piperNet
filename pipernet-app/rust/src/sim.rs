//! The simulation: a fleet of virtual nodes plus a god's-eye view of them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::bench;
use crate::crypto::{self, Id};
use crate::error::{Error, Result};
use crate::files::{self, FileInfo, Manifest};
use crate::network::{now, Network};
use crate::node::{Contact, Node, SentMsg, K, REPLICAS};
use crate::sites::{self, SiteInfo};

/// New nodes take the next kind from this fixed cycle, so the Python, Go and
/// Rust versions build the exact same network from the same seed.
const KIND_CYCLE: &str = "phone fridge laptop phone fridge server phone laptop fridge phone \
    laptop phone fridge laptop phone fridge server phone laptop fridge";
pub const KINDS: [&str; 4] = ["fridge", "laptop", "phone", "server"];
const TICK: Duration = Duration::from_secs(2);

/// The demo site, baked into the binary at compile time.
const DEMO_SITE: [(&str, &[u8]); 3] = [
    ("index.html", include_bytes!("../../pipernet/demo_site/index.html")),
    ("how.html", include_bytes!("../../pipernet/demo_site/how.html")),
    ("style.css", include_bytes!("../../pipernet/demo_site/style.css")),
];

#[derive(Clone)]
pub struct FileEntry {
    pub info: FileInfo,
    pub id: u64,
    pub via: String,
    pub ts: f64,
}

#[derive(Clone)]
pub struct SiteEntry {
    pub info: SiteInfo,
    pub via: String,
}

type Index = Arc<BTreeMap<String, String>>;

#[derive(Default)]
struct Inner {
    nodes: Vec<Arc<Node>>, // in creation order
    counts: HashMap<String, usize>,
    files: Vec<FileEntry>,
    sites: Vec<SiteEntry>,
    site_cache: HashMap<String, (Instant, Index)>,
    file_seq: u64,
    tasks: Vec<JoinHandle<()>>,
}

pub struct Simulation {
    pub net: Arc<Network>,
    seed: u64,
    initial: usize,
    pub gateway_port: AtomicU16,
    inner: Mutex<Inner>,
}

impl Simulation {
    pub fn new(nodes: usize, seed: u64, lat_lo: u64, lat_hi: u64, loss: f64) -> Arc<Simulation> {
        Arc::new(Simulation {
            net: Network::new(lat_lo, lat_hi, loss, seed),
            seed,
            initial: nodes,
            gateway_port: AtomicU16::new(0),
            inner: Mutex::default(),
        })
    }

    pub fn say(&self, text: String) {
        self.net.emit("log", json!({ "text": text }));
    }

    // ------------------------------------------------------------------ nodes

    pub fn nodes(&self) -> Vec<Arc<Node>> {
        self.inner.lock().unwrap().nodes.clone()
    }

    pub fn node(&self, name: &str) -> Result<Arc<Node>> {
        let found = self.nodes().into_iter().find(|n| n.name == name);
        found.ok_or_else(|| Error::NotFound(format!("no node named '{name}'")))
    }

    /// The named node, or any online node when no name is given.
    pub fn pick(&self, name: Option<&str>) -> Result<Arc<Node>> {
        match name.filter(|n| !n.is_empty()) {
            Some(name) => {
                let node = self.node(name)?;
                if node.is_online() { Ok(node) } else { Err(Error::NotFound(format!("{name} is offline"))) }
            }
            None => {
                let online = self.nodes().into_iter().find(|n| n.is_online());
                online.ok_or_else(|| Error::NotFound("every node is offline".into()))
            }
        }
    }

    fn new_node(&self, kind: Option<&str>) -> Arc<Node> {
        let mut inner = self.inner.lock().unwrap();
        let cycle: Vec<&str> = KIND_CYCLE.split_whitespace().collect();
        let kind = kind.filter(|k| KINDS.contains(k)).unwrap_or(cycle[inner.nodes.len() % cycle.len()]);
        let count = inner.counts.entry(kind.to_string()).or_insert(0);
        *count += 1;
        let name = format!("{kind}-{count:02}");
        let seed = crypto::sha256(format!("{}:{}", self.seed, name).as_bytes());
        let node = Node::new(&self.net, &name, kind, Some(seed));
        inner.nodes.push(node.clone());
        node
    }

    fn online_contact(&self, exclude: &Node) -> Option<Contact> {
        self.nodes().iter().find(|n| n.is_online() && n.id != exclude.id).map(|n| n.contact.clone())
    }

    /// One background task per node, ticking forever (until aborted in `stop`).
    fn start_maintenance(&self, node: Arc<Node>) {
        let task = tokio::spawn(async move {
            let mut rng = StdRng::seed_from_u64(node.id.0[2] as u64 * 256 + node.id.0[3] as u64);
            loop {
                tokio::time::sleep(TICK.mul_f64(rng.gen_range(0.7..1.3))).await;
                node.maintain().await;
            }
        });
        self.inner.lock().unwrap().tasks.push(task);
    }

    /// Build the network instantly and silently, then switch on latency.
    pub async fn start(&self, demo: bool, maintain: bool) -> Result<()> {
        let real = *self.net.conditions.lock().unwrap();
        *self.net.conditions.lock().unwrap() = crate::network::Conditions { lat_lo: 0, lat_hi: 0, ..real };
        self.net.quiet.store(true, Ordering::Relaxed);
        for _ in 0..self.initial {
            let node = self.new_node(None);
            node.bootstrap(self.online_contact(&node)).await?;
        }
        let mut rng = StdRng::seed_from_u64(self.seed);
        for node in self.nodes() {
            node.lookup(Id(rng.gen()), None).await; // second pass fills out routing tables
        }
        if demo {
            self.seed_demo().await?;
        }
        *self.net.conditions.lock().unwrap() = real;
        self.net.quiet.store(false, Ordering::Relaxed);
        if maintain {
            for node in self.nodes() {
                self.start_maintenance(node);
            }
        }
        self.say(format!("PiperNet is up: {} nodes", self.initial));
        Ok(())
    }

    pub fn stop(&self) {
        for task in self.inner.lock().unwrap().tasks.drain(..) {
            task.abort();
        }
    }

    async fn seed_demo(&self) -> Result<()> {
        let nodes = self.nodes();
        let content: BTreeMap<String, Vec<u8>> = DEMO_SITE.iter().map(|(p, d)| (p.to_string(), d.to_vec())).collect();
        self.publish("welcome", &content, Some(&nodes[0].name)).await?;
        let (text, _) = bench::sample("text", 48_000).expect("built-in sample");
        self.put_file("manifesto.txt", &text, Some(&nodes[1 % nodes.len()].name)).await?;
        if nodes.len() >= 4 {
            self.send(&nodes[2].name, &nodes[3].name, "Is this thing on?").await?;
            self.send(&nodes[3].name, &nodes[2].name, "Loud and clear. No servers involved.").await?;
        }
        Ok(())
    }

    pub async fn add_node(&self, kind: Option<&str>) -> Result<Arc<Node>> {
        let node = self.new_node(kind);
        node.bootstrap(self.online_contact(&node)).await?;
        self.start_maintenance(node.clone());
        self.net.emit("node", json!({"node": node.name, "state": "joined"}));
        Ok(node)
    }

    pub fn kill(&self, name: &str) -> Result<()> {
        if self.node(name)?.set_online(false) {
            self.net.emit("node", json!({"node": name, "state": "offline"}));
        }
        Ok(())
    }

    pub async fn revive(&self, name: &str) -> Result<()> {
        let node = self.node(name)?;
        if !node.set_online(true) {
            return Ok(());
        }
        self.net.emit("node", json!({"node": name, "state": "online"}));
        let _ = node.bootstrap(self.online_contact(&node)).await;
        let got = node.check_mailbox().await;
        if got > 0 {
            self.say(format!("{name} collected {got} message(s) from its mailbox"));
        }
        Ok(())
    }

    // ------------------------------------------------------------------ files

    pub async fn put_file(&self, name: &str, data: &[u8], via: Option<&str>) -> Result<FileEntry> {
        let node = self.pick(via)?;
        let info = files::put_file(&node, name, data).await?;
        self.net.emit("file", json!({"name": name, "via": node.name, "size": info.size, "stored": info.stored}));
        let mut inner = self.inner.lock().unwrap();
        inner.file_seq += 1;
        let entry = FileEntry { info, id: inner.file_seq, via: node.name.clone(), ts: now() };
        inner.files.push(entry.clone());
        Ok(entry)
    }

    pub async fn get_file(&self, link: &str, via: Option<&str>) -> Result<(Manifest, Vec<u8>)> {
        files::get_file(&*self.pick(via)?, link).await
    }

    pub fn file(&self, id: u64) -> Result<FileEntry> {
        let found = self.inner.lock().unwrap().files.iter().find(|f| f.id == id).cloned();
        found.ok_or_else(|| Error::NotFound(format!("no file with id {id}")))
    }

    // --------------------------------------------------------------- messages

    pub async fn send(&self, src: &str, dst: &str, text: &str) -> Result<SentMsg> {
        let to = self.node(dst)?.id;
        self.pick(Some(src))?.send_message(to, text).await
    }

    pub fn messages(&self) -> Vec<Value> {
        let nodes = self.nodes();
        let mut received: HashMap<(String, String), String> = HashMap::new();
        for n in &nodes {
            for m in &n.state.lock().unwrap().inbox {
                received.insert((n.name.clone(), m.id.clone()), m.via.clone());
            }
        }
        let mut out: Vec<(f64, Value)> = Vec::new();
        for n in &nodes {
            for m in &n.state.lock().unwrap().sent {
                let via = received.get(&(m.to.clone(), m.id.clone()));
                out.push((m.ts, json!({"id": m.id, "to": m.to, "text": m.text, "ts": m.ts, "status": m.status,
                                       "from": n.name, "received": via})));
            }
        }
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        let skip = out.len().saturating_sub(200);
        out.into_iter().skip(skip).map(|(_, v)| v).collect()
    }

    // ------------------------------------------------------------------ sites

    pub async fn publish(&self, name: &str, content: &BTreeMap<String, Vec<u8>>, via: Option<&str>) -> Result<SiteEntry> {
        let node = self.pick(via)?;
        let info = sites::publish(&node, name, content).await?;
        self.net.emit("site", json!({"name": info.name, "via": node.name, "files": info.files.len()}));
        let entry = SiteEntry { info, via: node.name.clone() };
        let mut inner = self.inner.lock().unwrap();
        inner.site_cache.remove(&entry.info.name);
        match inner.sites.iter_mut().find(|s| s.info.name == entry.info.name) {
            Some(existing) => *existing = entry.clone(),
            None => inner.sites.push(entry.clone()),
        }
        Ok(entry)
    }

    /// Gateway fetch: resolve the name and pull one file off the network.
    pub async fn site_file(&self, name: &str, path: &str, via: Option<&str>) -> Result<Vec<u8>> {
        let node = self.pick(via)?;
        let cached = self.inner.lock().unwrap().site_cache.get(name).cloned();
        let index = match cached {
            Some((until, index)) if until > Instant::now() => index,
            _ => {
                let link = sites::resolve(&node, name).await?;
                let index: Index = Arc::new(sites::load_index(&node, &link).await?);
                let fresh = (Instant::now() + Duration::from_secs(10), index.clone());
                self.inner.lock().unwrap().site_cache.insert(name.into(), fresh);
                index
            }
        };
        sites::fetch(&node, &index, path).await
    }

    // --------------------------------------------------------------- snapshot

    /// The whole network state as JSON, for the dashboard.
    pub fn snapshot(&self) -> Value {
        let mut holders: HashMap<String, Vec<String>> = HashMap::new();
        let mut online: HashSet<String> = HashSet::new();
        let mut nodes = Vec::new();
        for n in self.nodes() {
            let st = n.state.lock().unwrap();
            for key in st.blocks.keys() {
                holders.entry(key.hex()).or_default().push(n.name.clone());
            }
            if n.is_online() {
                online.insert(n.name.clone());
            }
            nodes.push(json!({
                "name": n.name, "kind": n.kind, "id": n.id.hex(), "online": n.is_online(),
                "peers": st.table.all().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
                "blocks": st.blocks.len(), "bytes": st.stored_bytes(), "records": st.records.len(),
                "inbox": st.inbox.len(), "mailbox": st.mailbox.values().map(|v| v.len()).sum::<usize>(),
            }));
        }
        let live = |block: &str| holders.get(block).map_or(0, |hs| hs.iter().filter(|h| online.contains(*h)).count());
        let placement = |mut row: Value, blocks: &[String]| {
            let mut held: BTreeMap<&str, usize> = BTreeMap::new();
            for h in blocks.iter().filter_map(|b| holders.get(b)).flatten() {
                *held.entry(h).or_default() += 1;
            }
            row["replicas"] = json!(blocks.iter().map(|b| live(b)).collect::<Vec<_>>());
            row["holders"] = json!(held);
            row
        };
        let want = REPLICAS.min(online.len()).max(1);
        let counts: Vec<usize> = holders.keys().map(|b| live(b)).collect();

        let inner = self.inner.lock().unwrap();
        let files: Vec<Value> = inner
            .files
            .iter()
            .map(|f| {
                let row = json!({"id": f.id, "name": f.info.name, "size": f.info.size, "stored": f.info.stored, "via": f.via, "ts": f.ts});
                placement(row, &f.info.blocks)
            })
            .collect();
        let sites: Vec<Value> = inner
            .sites
            .iter()
            .map(|s| {
                let row = json!({"name": s.info.name, "files": s.info.files, "size": s.info.size, "stored": s.info.stored, "via": s.via});
                placement(row, &s.info.blocks)
            })
            .collect();
        let cond = *self.net.conditions.lock().unwrap();
        json!({
            "nodes": nodes, "files": files, "sites": sites,
            "health": {
                "blocks": counts.len(),
                "healthy": counts.iter().filter(|&&r| r >= want).count(),
                "degraded": counts.iter().filter(|&&r| r > 0 && r < want).count(),
                "lost": counts.iter().filter(|&&r| r == 0).count(),
            },
            "net": {"latency_ms": [cond.lat_lo, cond.lat_hi], "loss": cond.loss,
                    "rpcs": self.net.rpcs.load(Ordering::Relaxed), "bytes": self.net.bytes.load(Ordering::Relaxed)},
            "config": {"k": K, "replicas": REPLICAS, "chunk": files::CHUNK, "kinds": KINDS,
                       "gateway_port": self.gateway_port.load(Ordering::Relaxed)},
        })
    }
}
