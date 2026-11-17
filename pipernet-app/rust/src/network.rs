//! The simulated wire.  Every virtual node lives in this process; an RPC is a
//! method call wrapped in simulated latency, packet loss and timeouts.  Each
//! RPC is also published as an event so the dashboard can animate it.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tokio::time::sleep;

use crate::crypto::Id;
use crate::error::{Error, Result};
use crate::node::{Contact, Node, Record};

/// Bytes shared between nodes without copying: cloning an Arc only bumps a counter.
pub type Blob = Arc<Vec<u8>>;

/// One thing that happened, sent to the dashboard as JSON.
pub type Event = Value;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Want {
    Block,
    Record,
}

/// Every RPC a node can receive.  An enum makes the compiler check that
/// `Node::handle` deals with every kind.
#[derive(Clone)]
pub enum Request {
    Ping,
    FindNode { target: Id },
    FindValue { target: Id, want: Want },
    Has { key: Id },
    Store { key: Id, value: Blob },
    StoreRecord { key: Id, record: Record },
    Deliver { blob: Blob },
    MailboxPut { recipient: Id, blob: Blob },
    MailboxGet,
}

impl Request {
    pub fn name(&self) -> &'static str {
        match self {
            Request::Ping => "ping",
            Request::FindNode { .. } => "find_node",
            Request::FindValue { .. } => "find_value",
            Request::Has { .. } => "has",
            Request::Store { .. } => "store",
            Request::StoreRecord { .. } => "store_record",
            Request::Deliver { .. } => "deliver",
            Request::MailboxPut { .. } => "mailbox_put",
            Request::MailboxGet => "mailbox_get",
        }
    }

    fn size(&self) -> usize {
        28 + match self {
            Request::Store { value, .. } => value.len(),
            Request::Deliver { blob } | Request::MailboxPut { blob, .. } => blob.len(),
            _ => 0,
        }
    }
}

/// Every RPC reply.  Handlers fill in only the fields they need.
#[derive(Default)]
pub struct Reply {
    pub ok: bool,
    pub nodes: Vec<Contact>,
    pub block: Option<Blob>,
    pub record: Option<Record>,
    pub has: bool,
    pub seq: i64,
    pub items: Vec<Blob>,
}

impl Reply {
    fn size(&self) -> usize {
        8 + 80 * self.nodes.len()
            + self.block.as_ref().map_or(0, |b| b.len())
            + self.items.iter().map(|b| b.len()).sum::<usize>()
    }
}

#[derive(Clone, Copy)]
pub struct Conditions {
    pub lat_lo: u64, // milliseconds
    pub lat_hi: u64,
    pub loss: f64,
}

pub struct Network {
    pub conditions: Mutex<Conditions>,
    rng: Mutex<StdRng>,
    nodes: RwLock<HashMap<Id, Arc<Node>>>,
    /// Fan-out channel: every subscriber (one per open dashboard) gets every event.
    pub events: broadcast::Sender<Event>,
    pub log: Mutex<VecDeque<Event>>,
    pub quiet: AtomicBool, // suppress events while bootstrapping
    pub rpcs: AtomicU64,
    pub bytes: AtomicU64,
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

impl Network {
    pub fn new(lat_lo: u64, lat_hi: u64, loss: f64, seed: u64) -> Arc<Network> {
        Arc::new(Network {
            conditions: Mutex::new(Conditions { lat_lo, lat_hi, loss }),
            rng: Mutex::new(StdRng::seed_from_u64(seed)),
            nodes: RwLock::new(HashMap::new()),
            events: broadcast::channel(8192).0,
            log: Mutex::new(VecDeque::new()),
            quiet: AtomicBool::new(false),
            rpcs: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        })
    }

    pub fn register(&self, node: Arc<Node>) {
        self.nodes.write().unwrap().insert(node.id, node);
    }

    /// Publish an event.  `fields` must be a JSON object.
    pub fn emit(&self, kind: &str, mut fields: Value) {
        if self.quiet.load(Ordering::Relaxed) {
            return;
        }
        fields["t"] = json!(kind);
        fields["ts"] = json!(now());
        if kind != "rpc" {
            let mut log = self.log.lock().unwrap();
            log.push_back(fields.clone());
            if log.len() > 200 {
                log.pop_front();
            }
        }
        let _ = self.events.send(fields); // an error only means nobody is listening
    }

    /// Carry one request from `src` to the node with id `dst` and return its reply.
    pub async fn rpc(&self, src: &Node, dst: Id, req: Request) -> Result<Reply> {
        let unreachable = || Error::Unreachable(req.name().into());
        if !src.is_online() {
            return Err(unreachable());
        }
        let target = self.nodes.read().unwrap().get(&dst).cloned();
        let cond = *self.conditions.lock().unwrap();
        let (out, back, lost) = {
            let mut rng = self.rng.lock().unwrap();
            let mut delay = || match cond.lat_hi {
                0 => Duration::ZERO,
                hi => Duration::from_micros(rng.gen_range(cond.lat_lo * 1000..=hi * 1000)),
            };
            (delay(), delay(), rng.gen::<f64>() < cond.loss)
        }; // the rng lock is released here, before we sleep

        let ok = !lost && target.as_ref().is_some_and(|t| t.is_online());
        self.rpcs.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(req.size() as u64, Ordering::Relaxed);
        self.emit(
            "rpc",
            json!({"src": src.name, "dst": target.as_ref().map(|t| &t.name), "m": req.name(),
                   "ok": ok, "ms": out.as_millis() as u64 * 2, "n": req.size()}),
        );
        let Some(target) = target.filter(|_| ok) else {
            sleep(Duration::from_millis(cond.lat_hi * 3)).await;
            return Err(unreachable());
        };
        sleep(out).await;
        if !target.is_online() {
            return Err(unreachable());
        }
        let reply = target.handle(&src.contact, req);
        self.bytes.fetch_add(reply.size() as u64, Ordering::Relaxed);
        sleep(back).await;
        Ok(reply)
    }
}
