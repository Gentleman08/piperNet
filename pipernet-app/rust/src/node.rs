//! A PiperNet node: Kademlia routing, block/record storage and mailboxes.
//!
//! Concurrency rule for this file: a node's mutable state lives in
//! `Mutex<State>`, and the lock is NEVER held across an `.await`.  Methods
//! copy what they need inside a `{ ... }` block, let the guard drop, then
//! talk to the network.  The compiler helps enforce this: a future holding a
//! std MutexGuard is not `Send`, so it could not be spawned as a task.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::future::join_all;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::crypto::{self, hkey, Id, Identity};
use crate::error::{Error, Result};
use crate::network::{now, Blob, Network, Reply, Request, Want};

pub const K: usize = 8; // routing bucket size and lookup width
pub const ALPHA: usize = 3; // parallel queries per lookup round
pub const REPLICAS: usize = 3; // copies kept of every block, record and mailbox item
const MAILBOX_TTL: Duration = Duration::from_secs(3600);
const MAILBOX_CAP: usize = 200;

#[derive(Clone, Debug)]
pub struct Contact {
    pub id: Id,
    pub name: String,
    pub box_pub: [u8; 32],
    /// Carried so a real network could check that `id` really is the hash of
    /// this key.  The simulation trusts its own transport, so nothing reads it.
    #[allow(dead_code)]
    pub sign_pub: [u8; 32],
}

pub fn sort_by_distance(contacts: &mut [Contact], target: &Id) {
    contacts.sort_by_key(|c| c.id.distance(target));
}

// ------------------------------------------------------------ routing table

/// Kademlia's k-buckets: bucket i holds peers whose id first differs from
/// ours at bit i.  Within a bucket, most recently seen is last.
pub struct RoutingTable {
    own: Id,
    buckets: Vec<Vec<Contact>>,
    seen: HashMap<Id, Instant>,
}

impl RoutingTable {
    fn new(own: Id) -> Self {
        RoutingTable { own, buckets: vec![Vec::new(); 160], seen: HashMap::new() }
    }

    pub fn add(&mut self, c: &Contact) {
        let Some(i) = self.own.bucket_index(&c.id) else { return }; // that's us
        let bucket = &mut self.buckets[i];
        if let Some(at) = bucket.iter().position(|x| x.id == c.id) {
            bucket.remove(at); // already known: move to the "recently seen" end
        } else if bucket.len() >= K {
            return; // bucket full; dead entries are evicted when a call fails
        }
        bucket.push(c.clone());
        self.seen.insert(c.id, Instant::now());
    }

    fn remove(&mut self, id: &Id) {
        if let Some(i) = self.own.bucket_index(id) {
            self.buckets[i].retain(|c| c.id != *id);
            self.seen.remove(id);
        }
    }

    fn get(&self, id: &Id) -> Option<&Contact> {
        self.buckets[self.own.bucket_index(id)?].iter().find(|c| c.id == *id)
    }

    pub fn all(&self) -> Vec<Contact> {
        self.buckets.iter().flatten().cloned().collect()
    }

    pub fn closest(&self, target: &Id, n: usize) -> Vec<Contact> {
        let mut all = self.all();
        sort_by_distance(&mut all, target);
        all.truncate(n);
        all
    }

    fn stalest(&self, n: usize) -> Vec<Contact> {
        let mut all = self.all();
        all.sort_by_key(|c| self.seen.get(&c.id).copied());
        all.truncate(n);
        all
    }
}

// ----------------------------------------------------------- signed records

/// A signed, updatable DHT entry: a node profile or a site name.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub box_pub: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    pub seq: i64,
    pub sign_pub: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sig: String,
}

pub fn profile_key(node_id: &Id) -> Id {
    hkey(&[b"profile:".as_slice(), &node_id.0].concat())
}

pub fn name_key(name: &str) -> Id {
    hkey(format!("name:{}", name.to_lowercase()).as_bytes())
}

impl Record {
    /// The bytes covered by the signature: the record without `sig`.
    fn signed_bytes(&self) -> Vec<u8> {
        let unsigned = Record { sig: String::new(), ..self.clone() };
        serde_json::to_vec(&unsigned).expect("records always serialise")
    }

    fn sign(mut self, identity: &Identity) -> Record {
        self.sign_pub = hex::encode(identity.sign_pub);
        self.seq = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64);
        self.sig = hex::encode(identity.sign(&self.signed_bytes()));
        self
    }

    pub fn profile(identity: &Identity, name: &str) -> Record {
        Record { kind: "profile".into(), name: name.into(), box_pub: hex::encode(identity.box_pub), ..Default::default() }
            .sign(identity)
    }

    pub fn name(identity: &Identity, name: &str, target: &str) -> Record {
        Record { kind: "name".into(), name: name.to_lowercase(), target: target.into(), ..Default::default() }
            .sign(identity)
    }

    /// Check the signature, that the record belongs under `key`, and that it
    /// may replace `existing` (same owner, sequence number not older).
    pub fn valid(&self, key: &Id, existing: Option<&Record>) -> bool {
        let (Ok(sign_pub), Ok(sig)) = (hex::decode(&self.sign_pub), hex::decode(&self.sig)) else {
            return false;
        };
        if !crypto::verify(&sign_pub, &sig, &self.signed_bytes()) {
            return false;
        }
        let right_place = match self.kind.as_str() {
            "profile" => *key == profile_key(&crypto::node_id_for(&sign_pub)),
            "name" => *key == name_key(&self.name),
            _ => false,
        };
        // Names are first-come: only the owner may update, and never backwards.
        right_place && existing.map_or(true, |old| old.sign_pub == self.sign_pub && self.seq >= old.seq)
    }
}

// --------------------------------------------------------------------- node

#[derive(Clone, Serialize)]
pub struct InboxMsg {
    pub id: String,
    pub from: String,
    pub text: String,
    pub ts: f64,
    pub via: String,
}

#[derive(Clone, Serialize)]
pub struct SentMsg {
    pub id: String,
    pub to: String,
    pub text: String,
    pub ts: f64,
    pub status: String,
}

/// The signed plaintext inside a sealed message.
#[derive(Clone, Serialize, Deserialize)]
struct Envelope {
    id: String,
    from: String,
    from_name: String,
    to: String,
    ts: f64,
    text: String,
    sign_pub: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    sig: String,
}

impl Envelope {
    fn signed_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(&Envelope { sig: String::new(), ..self.clone() }).expect("envelopes always serialise")
    }
}

/// Everything about a node that changes while it runs.
pub struct State {
    pub table: RoutingTable,
    pub blocks: HashMap<Id, Blob>,
    pub records: HashMap<Id, Record>,
    pub mailbox: HashMap<Id, Vec<(Instant, Blob)>>,
    pub inbox: Vec<InboxMsg>,
    pub sent: Vec<SentMsg>,
    seen: HashSet<String>, // message ids already delivered
    repair: HashSet<Id>,   // keys waiting to be re-replicated
    rng: StdRng,
}

impl State {
    pub fn stored_bytes(&self) -> usize {
        self.blocks.values().map(|b| b.len()).sum()
    }
}

pub struct Node {
    pub net: Arc<Network>,
    pub name: String,
    pub kind: String,
    pub identity: Identity,
    pub id: Id,
    pub contact: Contact,
    online: AtomicBool,
    pub state: Mutex<State>,
}

/// What a lookup found.
#[derive(Default)]
pub struct Found {
    pub block: Option<Blob>,
    pub record: Option<Record>,
    /// Live nodes nearest the target, closest first.
    pub closest: Vec<Contact>,
}

impl Node {
    pub fn new(net: &Arc<Network>, name: &str, kind: &str, seed: Option<[u8; 32]>) -> Arc<Node> {
        let identity = Identity::new(seed);
        let id = identity.node_id;
        let node = Arc::new(Node {
            net: net.clone(),
            name: name.into(),
            kind: kind.into(),
            contact: Contact { id, name: name.into(), box_pub: identity.box_pub, sign_pub: identity.sign_pub },
            id,
            identity,
            online: AtomicBool::new(true),
            state: Mutex::new(State {
                table: RoutingTable::new(id),
                blocks: HashMap::new(),
                records: HashMap::new(),
                mailbox: HashMap::new(),
                inbox: Vec::new(),
                sent: Vec::new(),
                seen: HashSet::new(),
                repair: HashSet::new(),
                rng: StdRng::seed_from_u64(u64::from_be_bytes(id.0[..8].try_into().unwrap())),
            }),
        });
        net.register(node.clone());
        node
    }

    pub fn is_online(&self) -> bool {
        self.online.load(Ordering::Relaxed)
    }

    /// Returns true if the state actually changed.
    pub fn set_online(&self, online: bool) -> bool {
        self.online.swap(online, Ordering::Relaxed) != online
    }

    // -------------------------------------------------------------- transport

    /// RPC with one retry.  Updates the routing table either way.
    pub async fn call(&self, c: &Contact, req: Request) -> Result<Reply> {
        for attempt in 0..2 {
            match self.net.rpc(self, c.id, req.clone()).await {
                Ok(reply) => {
                    self.state.lock().unwrap().table.add(c);
                    return Ok(reply);
                }
                Err(e) if attempt == 1 || !self.is_online() => {
                    if self.is_online() {
                        self.peer_dead(&c.id);
                    }
                    return Err(e);
                }
                Err(_) => {} // first failure: try once more
            }
        }
        unreachable!("the loop always returns on its second pass")
    }

    /// Forget a silent peer and queue repair of what it was holding.
    fn peer_dead(&self, id: &Id) {
        let mut st = self.state.lock().unwrap();
        if st.table.get(id).is_none() {
            return;
        }
        let held: Vec<Id> = st.blocks.keys().chain(st.records.keys()).copied().collect();
        for key in held {
            let near = self.targets(&key, st.table.closest(&key, REPLICAS));
            if near.iter().any(|c| c.id == *id) {
                st.repair.insert(key);
            }
        }
        st.table.remove(id);
    }

    /// The REPLICAS nodes closest to `key`, chosen from `closest` plus ourselves.
    fn targets(&self, key: &Id, mut closest: Vec<Contact>) -> Vec<Contact> {
        closest.push(self.contact.clone());
        sort_by_distance(&mut closest, key);
        closest.truncate(REPLICAS);
        closest
    }

    /// Run one incoming RPC.  This is the only way other nodes touch our state.
    pub fn handle(&self, sender: &Contact, req: Request) -> Reply {
        let mut st = self.state.lock().unwrap();
        st.table.add(sender);
        let find_node = |st: &State, target: &Id| -> Vec<Contact> {
            st.table.closest(target, K).into_iter().filter(|c| c.id != sender.id).collect()
        };
        match req {
            Request::Ping => Reply { ok: true, ..Default::default() },
            Request::FindNode { target } => Reply { nodes: find_node(&st, &target), ..Default::default() },
            Request::FindValue { target, want } => Reply {
                nodes: find_node(&st, &target),
                block: if want == Want::Block { st.blocks.get(&target).cloned() } else { None },
                record: if want == Want::Record { st.records.get(&target).cloned() } else { None },
                ..Default::default()
            },
            Request::Has { key } => Reply {
                has: st.blocks.contains_key(&key),
                seq: st.records.get(&key).map_or(-1, |r| r.seq),
                ..Default::default()
            },
            Request::Store { key, value } => {
                let ok = hkey(&value) == key; // refuse data that does not match its address
                if ok {
                    st.blocks.insert(key, value);
                }
                Reply { ok, ..Default::default() }
            }
            Request::StoreRecord { key, record } => {
                let ok = record.valid(&key, st.records.get(&key));
                if ok {
                    st.records.insert(key, record);
                }
                Reply { ok, ..Default::default() }
            }
            Request::Deliver { blob } => Reply { ok: self.receive(&mut st, &blob, "direct"), ..Default::default() },
            Request::MailboxPut { recipient, blob } => {
                Reply { ok: mailbox_put(&mut st, recipient, blob), ..Default::default() }
            }
            // The simulated transport vouches for `sender`; a real network would
            // need a signed challenge before handing a mailbox over.
            Request::MailboxGet => Reply {
                items: st.mailbox.remove(&sender.id).unwrap_or_default().into_iter().map(|(_, b)| b).collect(),
                ..Default::default()
            },
        }
    }

    // ----------------------------------------------------------------- lookup

    /// Iterative Kademlia lookup.  Block lookups stop at the first valid copy;
    /// record lookups run to the end and return the newest valid record.
    pub async fn lookup(&self, target: Id, want: Option<Want>) -> Found {
        let mut record = None;
        let mut short: HashMap<Id, Contact> = HashMap::new();
        {
            let st = self.state.lock().unwrap();
            if want == Some(Want::Block) {
                if let Some(block) = st.blocks.get(&target) {
                    return Found { block: Some(block.clone()), ..Default::default() };
                }
            }
            if want == Some(Want::Record) {
                record = st.records.get(&target).cloned();
            }
            short.extend(st.table.closest(&target, K).into_iter().map(|c| (c.id, c)));
        } // lock released here, before any await

        let (mut queried, mut dead) = (HashSet::new(), HashSet::new());
        let req = match want {
            None => Request::FindNode { target },
            Some(want) => Request::FindValue { target, want },
        };
        loop {
            let mut closest: Vec<Contact> = short.values().filter(|c| !dead.contains(&c.id)).cloned().collect();
            sort_by_distance(&mut closest, &target);
            closest.truncate(K);
            let todo: Vec<Contact> = closest.iter().filter(|c| !queried.contains(&c.id)).take(ALPHA).cloned().collect();
            if todo.is_empty() {
                return Found { block: None, record, closest };
            }
            queried.extend(todo.iter().map(|c| c.id));

            // Ask up to ALPHA peers at once and wait for all the answers.
            let replies = join_all(todo.iter().map(|c| self.call(c, req.clone()))).await;

            for (c, reply) in todo.iter().zip(replies) {
                let Ok(reply) = reply else {
                    dead.insert(c.id);
                    continue;
                };
                for nc in reply.nodes {
                    if nc.id != self.id {
                        short.entry(nc.id).or_insert(nc);
                    }
                }
                if let Some(block) = reply.block.filter(|b| hkey(b) == target) {
                    return Found { block: Some(block), record: None, closest };
                }
                if let Some(found) = reply.record.filter(|r| r.valid(&target, None)) {
                    let newer = record.as_ref().map_or(true, |old: &Record| found.sign_pub == old.sign_pub && found.seq > old.seq);
                    if newer {
                        record = Some(found);
                    }
                }
            }
        }
    }

    pub async fn bootstrap(&self, seed: Option<Contact>) -> Result<()> {
        if let Some(seed) = seed {
            self.state.lock().unwrap().table.add(&seed);
        }
        self.lookup(self.id, None).await;
        self.put_record(profile_key(&self.id), Record::profile(&self.identity, &self.name)).await
    }

    // ----------------------------------------------------------------- blocks

    pub async fn put_block(&self, data: Vec<u8>) -> Result<Id> {
        let key = hkey(&data);
        let data: Blob = Arc::new(data);
        let closest = self.lookup(key, None).await.closest;
        let targets = self.targets(&key, closest);
        let stores = targets.iter().map(|c| {
            let data = data.clone();
            async move {
                if c.id == self.id {
                    self.state.lock().unwrap().blocks.insert(key, data);
                    return true;
                }
                self.call(c, Request::Store { key, value: data }).await.is_ok_and(|r| r.ok)
            }
        });
        if join_all(stores).await.contains(&true) {
            Ok(key)
        } else {
            Err(Error::Unreachable("no node accepted the block".into()))
        }
    }

    pub async fn get_block(&self, key: Id) -> Result<Blob> {
        let found = self.lookup(key, Some(Want::Block)).await;
        found.block.ok_or_else(|| Error::NotFound(format!("block {} not found", &key.hex()[..12])))
    }

    // ---------------------------------------------------------------- records

    pub async fn put_record(&self, key: Id, record: Record) -> Result<()> {
        let found = self.lookup(key, Some(Want::Record)).await;
        if !record.valid(&key, found.record.as_ref()) {
            return Err(Error::Forbidden("record rejected: name is owned by another key".into()));
        }
        let mut accepted = 0;
        for c in self.targets(&key, found.closest) {
            if c.id == self.id {
                self.state.lock().unwrap().records.insert(key, record.clone());
                accepted += 1;
            } else if self.call(&c, Request::StoreRecord { key, record: record.clone() }).await.is_ok_and(|r| r.ok) {
                accepted += 1;
            }
        }
        if accepted == 0 {
            return Err(Error::Forbidden("record rejected by the network".into()));
        }
        Ok(())
    }

    pub async fn get_record(&self, key: Id) -> Result<Record> {
        let found = self.lookup(key, Some(Want::Record)).await;
        found.record.ok_or_else(|| Error::NotFound("record not found".into()))
    }

    // -------------------------------------------------------------- messaging

    async fn find_contact(&self, id: Id) -> Result<Contact> {
        if let Some(c) = self.state.lock().unwrap().table.get(&id).cloned() {
            return Ok(c);
        }
        let rec = self.get_record(profile_key(&id)).await?;
        let key = |hex_text: &str| -> Result<[u8; 32]> {
            hex::decode(hex_text).ok().and_then(|b| b.try_into().ok()).ok_or_else(|| Error::Crypto("bad key in profile".into()))
        };
        Ok(Contact { id, name: rec.name.clone(), box_pub: key(&rec.box_pub)?, sign_pub: key(&rec.sign_pub)? })
    }

    /// End-to-end encrypted message: delivered directly when the recipient is
    /// online, otherwise left in mailboxes on the nodes closest to it.
    pub async fn send_message(&self, to: Id, text: &str) -> Result<SentMsg> {
        let dst = self.find_contact(to).await?;
        let mut env = Envelope {
            id: hex::encode(crypto::random_bytes::<8>()),
            from: self.id.hex(),
            from_name: self.name.clone(),
            to: to.hex(),
            ts: now(),
            text: text.into(),
            sign_pub: hex::encode(self.identity.sign_pub),
            sig: String::new(),
        };
        env.sig = hex::encode(self.identity.sign(&env.signed_bytes()));
        let plain = serde_json::to_vec(&env).expect("envelopes always serialise");
        let blob: Blob = Arc::new(crypto::seal(&dst.box_pub, &plain));

        let mut status = "delivered";
        if self.call(&dst, Request::Deliver { blob: blob.clone() }).await.is_err() {
            status = "mailboxed";
            let mut closest = self.lookup(to, None).await.closest;
            closest.retain(|c| c.id != to);
            let mut held = 0;
            for c in self.targets(&to, closest) {
                let ok = if c.id == self.id {
                    mailbox_put(&mut self.state.lock().unwrap(), to, blob.clone())
                } else {
                    self.call(&c, Request::MailboxPut { recipient: to, blob: blob.clone() }).await.is_ok_and(|r| r.ok)
                };
                held += ok as usize;
            }
            if held == 0 {
                return Err(Error::Unreachable("no node would hold the message".into()));
            }
        }
        let sent = SentMsg { id: env.id.clone(), to: dst.name.clone(), text: text.into(), ts: env.ts, status: status.into() };
        self.state.lock().unwrap().sent.push(sent.clone());
        self.net.emit("msg", json!({"src": self.name, "dst": dst.name, "status": status, "id": env.id}));
        Ok(sent)
    }

    /// Open, verify and file one sealed message.
    pub fn receive(&self, st: &mut State, blob: &[u8], via: &str) -> bool {
        let Ok(plain) = self.identity.open(blob) else { return false };
        let Ok(env) = serde_json::from_slice::<Envelope>(&plain) else { return false };
        let (Ok(sign_pub), Ok(sig)) = (hex::decode(&env.sign_pub), hex::decode(&env.sig)) else { return false };
        if !crypto::verify(&sign_pub, &sig, &env.signed_bytes()) {
            return false;
        }
        if crypto::node_id_for(&sign_pub).hex() != env.from || env.to != self.id.hex() {
            return false;
        }
        if st.seen.insert(env.id.clone()) {
            self.net.emit("inbox", json!({"node": self.name, "src": env.from_name, "via": via, "id": env.id}));
            st.inbox.push(InboxMsg { id: env.id, from: env.from_name, text: env.text, ts: env.ts, via: via.into() });
        }
        true
    }

    /// Collect messages left for us while we were offline.
    pub async fn check_mailbox(&self) -> usize {
        let closest = self.lookup(self.id, None).await.closest;
        let before = {
            let mut st = self.state.lock().unwrap();
            let before = st.inbox.len();
            for (_, blob) in st.mailbox.remove(&self.id).unwrap_or_default() {
                self.receive(&mut st, &blob, "mailbox");
            }
            before
        };
        for c in closest {
            if let Ok(reply) = self.call(&c, Request::MailboxGet).await {
                let mut st = self.state.lock().unwrap();
                for blob in reply.items {
                    self.receive(&mut st, &blob, "mailbox");
                }
            }
        }
        self.state.lock().unwrap().inbox.len() - before
    }

    // ------------------------------------------------------------ maintenance

    /// Make sure the REPLICAS nodes closest to `key` all hold it.
    async fn replicate(&self, key: Id) {
        let closest = self.lookup(key, None).await.closest;
        let (block, record) = {
            let st = self.state.lock().unwrap();
            (st.blocks.get(&key).cloned(), st.records.get(&key).cloned())
        };
        for c in self.targets(&key, closest) {
            if c.id == self.id {
                continue;
            }
            let Ok(have) = self.call(&c, Request::Has { key }).await else { continue };
            if let Some(block) = block.clone().filter(|_| !have.has) {
                if self.call(&c, Request::Store { key, value: block }).await.is_ok() {
                    self.net.emit("repair", json!({"src": self.name, "dst": c.name, "key": &key.hex()[..10]}));
                }
            }
            if let Some(record) = record.clone().filter(|r| have.seq < r.seq) {
                let _ = self.call(&c, Request::StoreRecord { key, record }).await;
            }
        }
    }

    /// One maintenance tick: probe stale peers, repair, expire old mailbox items.
    pub async fn maintain(&self) {
        if !self.is_online() {
            return;
        }
        let stale = self.state.lock().unwrap().table.stalest(2);
        for c in stale {
            let _ = self.call(&c, Request::Ping).await;
        }
        let keys: Vec<Id> = {
            let mut st = self.state.lock().unwrap();
            let mut keys: Vec<Id> = st.repair.iter().take(6).copied().collect();
            for key in &keys {
                st.repair.remove(key);
            }
            if keys.is_empty() && st.rng.gen::<f64>() < 0.3 {
                // slow background sweep as a safety net
                let mut held: Vec<Id> = st.blocks.keys().chain(st.records.keys()).copied().collect();
                held.sort();
                if !held.is_empty() {
                    let pick = st.rng.gen_range(0..held.len());
                    keys.push(held[pick]);
                }
            }
            let cutoff = Instant::now().checked_sub(MAILBOX_TTL);
            st.mailbox.retain(|_, items| {
                items.retain(|(at, _)| cutoff.map_or(true, |cutoff| *at > cutoff));
                !items.is_empty()
            });
            keys
        };
        for key in keys {
            if self.is_online() {
                self.replicate(key).await;
            }
        }
    }
}

fn mailbox_put(st: &mut State, recipient: Id, blob: Blob) -> bool {
    let mailbox = st.mailbox.entry(recipient).or_default();
    if mailbox.len() >= MAILBOX_CAP || blob.len() > 64 * 1024 {
        return false;
    }
    mailbox.push((Instant::now(), blob));
    true
}
