package main

// A PiperNet node: Kademlia routing, block/record storage and mailboxes.
//
// Concurrency rule for this file: a node's state is guarded by node.mu, and
// the lock is NEVER held while waiting on the network.  Methods copy what
// they need under the lock, release it, then make RPCs.

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	mrand "math/rand"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const (
	K          = 8 // routing bucket size and lookup width
	Alpha      = 3 // parallel queries per lookup round
	Replicas   = 3 // copies kept of every block, record and mailbox item
	mailboxTTL = time.Hour
	mailboxCap = 200
)

var (
	ErrNotFound  = errors.New("not found")
	ErrForbidden = errors.New("forbidden")
	ErrBad       = errors.New("bad request")
)

type Contact struct {
	ID      ID
	Name    string
	BoxPub  []byte
	SignPub []byte
}

func sortByDistance(cs []Contact, target ID) {
	sort.Slice(cs, func(i, j int) bool { return closer(cs[i].ID, cs[j].ID, target) })
}

// ---------------------------------------------------------- routing table

// routingTable is Kademlia's k-buckets: bucket i holds peers whose id first
// differs from ours at bit i.  Within a bucket, most recently seen is last.
type routingTable struct {
	own     ID
	buckets [160][]Contact
	seen    map[ID]time.Time
}

func (t *routingTable) add(c Contact) {
	if c.ID == t.own {
		return
	}
	b := &t.buckets[bucketIndex(c.ID, t.own)]
	for i, x := range *b {
		if x.ID == c.ID { // already known: move to the "recently seen" end
			copy((*b)[i:], (*b)[i+1:])
			(*b)[len(*b)-1] = c
			t.seen[c.ID] = time.Now()
			return
		}
	}
	if len(*b) >= K {
		return // bucket full; dead entries are evicted when a call fails
	}
	*b = append(*b, c)
	t.seen[c.ID] = time.Now()
}

func (t *routingTable) remove(id ID) {
	if id == t.own {
		return
	}
	b := &t.buckets[bucketIndex(id, t.own)]
	for i, x := range *b {
		if x.ID == id {
			*b = append((*b)[:i], (*b)[i+1:]...)
			break
		}
	}
	delete(t.seen, id)
}

func (t *routingTable) get(id ID) (Contact, bool) {
	if id == t.own {
		return Contact{}, false
	}
	for _, x := range t.buckets[bucketIndex(id, t.own)] {
		if x.ID == id {
			return x, true
		}
	}
	return Contact{}, false
}

func (t *routingTable) all() []Contact {
	out := []Contact{}
	for i := range t.buckets {
		out = append(out, t.buckets[i]...)
	}
	return out
}

func (t *routingTable) closest(target ID, n int) []Contact {
	cs := t.all()
	sortByDistance(cs, target)
	return cs[:min(n, len(cs))]
}

func (t *routingTable) stalest(n int) []Contact {
	cs := t.all()
	sort.Slice(cs, func(i, j int) bool { return t.seen[cs[i].ID].Before(t.seen[cs[j].ID]) })
	return cs[:min(n, len(cs))]
}

// --------------------------------------------------------- signed records

// Record is a signed, updatable DHT entry: a node profile or a site name.
type Record struct {
	Kind    string `json:"kind"`
	Name    string `json:"name"`
	BoxPub  string `json:"box_pub,omitempty"`
	Target  string `json:"target,omitempty"`
	Seq     int64  `json:"seq"`
	SignPub string `json:"sign_pub"`
	Sig     string `json:"sig,omitempty"`
}

func profileKey(nodeID ID) ID   { return hkey(append([]byte("profile:"), nodeID[:]...)) }
func nameKey(name string) ID    { return hkey([]byte("name:" + strings.ToLower(name))) }
func (r Record) signed() []byte { r.Sig = ""; b, _ := json.Marshal(r); return b }

func signRecord(id *Identity, r Record) *Record {
	r.SignPub = hex.EncodeToString(id.SignPub)
	r.Seq = time.Now().UnixNano()
	r.Sig = hex.EncodeToString(id.Sign(r.signed()))
	return &r
}

func makeProfile(id *Identity, name string) *Record {
	return signRecord(id, Record{Kind: "profile", Name: name, BoxPub: hex.EncodeToString(id.BoxPub)})
}

func makeName(id *Identity, name, target string) *Record {
	return signRecord(id, Record{Kind: "name", Name: strings.ToLower(name), Target: target})
}

// validRecord checks the signature, that the record belongs under key, and
// that it may replace existing (same owner, sequence number not older).
func validRecord(key ID, rec, existing *Record) bool {
	if rec == nil {
		return false
	}
	signPub, err1 := hex.DecodeString(rec.SignPub)
	sig, err2 := hex.DecodeString(rec.Sig)
	if err1 != nil || err2 != nil || !verify(signPub, sig, rec.signed()) {
		return false
	}
	switch rec.Kind {
	case "profile":
		if key != profileKey(nodeIDFor(signPub)) {
			return false
		}
	case "name":
		if key != nameKey(rec.Name) {
			return false
		}
	default:
		return false
	}
	if existing != nil {
		if existing.SignPub != rec.SignPub {
			return false // names are first-come: only the owner may update
		}
		if rec.Seq < existing.Seq {
			return false
		}
	}
	return true
}

// ------------------------------------------------------------------- node

type mailItem struct {
	at   time.Time
	blob []byte
}

type InboxMsg struct {
	ID   string  `json:"id"`
	From string  `json:"from"`
	Text string  `json:"text"`
	TS   float64 `json:"ts"`
	Via  string  `json:"via"`
}

type SentMsg struct {
	ID     string  `json:"id"`
	To     string  `json:"to"`
	Text   string  `json:"text"`
	TS     float64 `json:"ts"`
	Status string  `json:"status"`
}

// envelope is the signed plaintext inside a sealed message.
type envelope struct {
	ID       string  `json:"id"`
	From     string  `json:"from"`
	FromName string  `json:"from_name"`
	To       string  `json:"to"`
	TS       float64 `json:"ts"`
	Text     string  `json:"text"`
	SignPub  string  `json:"sign_pub"`
	Sig      string  `json:"sig,omitempty"`
}

func (e envelope) signed() []byte { e.Sig = ""; b, _ := json.Marshal(e); return b }

type Node struct {
	net      *Network
	Name     string
	Kind     string
	identity *Identity
	ID       ID
	Contact  Contact
	online   atomic.Bool

	mu      sync.Mutex // guards everything below
	table   routingTable
	blocks  map[ID][]byte
	records map[ID]*Record
	mailbox map[ID][]mailItem
	inbox   []InboxMsg
	sent    []SentMsg
	seen    map[string]bool // message ids already delivered
	repair  map[ID]bool     // keys waiting to be re-replicated
	rng     *mrand.Rand
}

func NewNode(net *Network, name, kind string, seed []byte) *Node {
	id := NewIdentity(seed)
	n := &Node{
		net: net, Name: name, Kind: kind, identity: id, ID: id.NodeID,
		Contact: Contact{id.NodeID, name, id.BoxPub, id.SignPub},
		table:   routingTable{own: id.NodeID, seen: map[ID]time.Time{}},
		blocks:  map[ID][]byte{}, records: map[ID]*Record{}, mailbox: map[ID][]mailItem{},
		inbox: []InboxMsg{}, sent: []SentMsg{}, seen: map[string]bool{}, repair: map[ID]bool{},
		rng: mrand.New(mrand.NewSource(int64(id.NodeID[0])<<8 | int64(id.NodeID[1]))),
	}
	n.online.Store(true)
	net.register(n)
	return n
}

// -------------------------------------------------------------- transport

// call sends an RPC with one retry and updates the routing table either way.
func (n *Node) call(c Contact, req Request) (Response, error) {
	for attempt := 0; ; attempt++ {
		res, err := n.net.rpc(n, c.ID, req)
		if err == nil {
			n.mu.Lock()
			n.table.add(c)
			n.mu.Unlock()
			return res, nil
		}
		if !n.online.Load() {
			return res, err
		}
		if attempt == 1 {
			n.peerDead(c.ID)
			return res, err
		}
	}
}

// peerDead forgets a silent peer and queues repair of what it was holding.
func (n *Node) peerDead(id ID) {
	n.mu.Lock()
	defer n.mu.Unlock()
	if _, known := n.table.get(id); !known {
		return
	}
	check := func(key ID) {
		for _, c := range n.targetsLocked(key, n.table.closest(key, Replicas)) {
			if c.ID == id {
				n.repair[key] = true
			}
		}
	}
	for key := range n.blocks {
		check(key)
	}
	for key := range n.records {
		check(key)
	}
	n.table.remove(id)
}

// targetsLocked picks the Replicas nodes closest to key from `closest` plus
// ourselves.  It reads no node state, so the name is just a reminder that it
// is safe to call with or without the lock.
func (n *Node) targetsLocked(key ID, closest []Contact) []Contact {
	cs := append([]Contact{n.Contact}, closest...)
	sortByDistance(cs, key)
	return cs[:min(Replicas, len(cs))]
}

// handle runs one incoming RPC.  It is the only way other nodes touch our state.
func (n *Node) handle(sender Contact, req Request) Response {
	n.mu.Lock()
	defer n.mu.Unlock()
	n.table.add(sender)
	findNode := func() []Contact {
		out := []Contact{}
		for _, c := range n.table.closest(req.Target, K) {
			if c.ID != sender.ID {
				out = append(out, c)
			}
		}
		return out
	}
	switch req.Method {
	case "ping":
		return Response{OK: true}
	case "find_node":
		return Response{Nodes: findNode()}
	case "find_value":
		res := Response{Nodes: findNode()}
		if req.Want == "block" {
			res.Block = n.blocks[req.Target]
		} else {
			res.Record = n.records[req.Target]
		}
		return res
	case "has":
		res := Response{Seq: -1}
		_, res.Has = n.blocks[req.Key]
		if rec := n.records[req.Key]; rec != nil {
			res.Seq = rec.Seq
		}
		return res
	case "store":
		if hkey(req.Value) != req.Key {
			return Response{} // refuse data that does not match its address
		}
		n.blocks[req.Key] = req.Value
		return Response{OK: true}
	case "store_record":
		if !validRecord(req.Key, req.Record, n.records[req.Key]) {
			return Response{}
		}
		n.records[req.Key] = req.Record
		return Response{OK: true}
	case "deliver":
		return Response{OK: n.receiveLocked(req.Blob, "direct")}
	case "mailbox_put":
		return Response{OK: n.mailboxPutLocked(req.Recipient, req.Blob)}
	case "mailbox_get":
		// The simulated transport vouches for `sender`; a real network would
		// need a signed challenge before handing a mailbox over.
		items := [][]byte{}
		for _, m := range n.mailbox[sender.ID] {
			items = append(items, m.blob)
		}
		delete(n.mailbox, sender.ID)
		return Response{Items: items}
	}
	return Response{}
}

func (n *Node) mailboxPutLocked(recipient ID, blob []byte) bool {
	if len(n.mailbox[recipient]) >= mailboxCap || len(blob) > 64*1024 {
		return false
	}
	n.mailbox[recipient] = append(n.mailbox[recipient], mailItem{time.Now(), blob})
	return true
}

// ----------------------------------------------------------------- lookup

// lookup is the iterative Kademlia search.  want is "", "block" or "record".
// Block lookups stop at the first valid copy; record lookups run to the end
// and return the newest valid record.  closest holds the live nodes nearest
// the target.
func (n *Node) lookup(target ID, want string) (block []byte, rec *Record, closest []Contact) {
	n.mu.Lock()
	if b, ok := n.blocks[target]; ok && want == "block" {
		n.mu.Unlock()
		return b, nil, nil
	}
	if want == "record" {
		rec = n.records[target]
	}
	short := map[ID]Contact{}
	for _, c := range n.table.closest(target, K) {
		short[c.ID] = c
	}
	n.mu.Unlock()

	queried, dead := map[ID]bool{}, map[ID]bool{}
	for {
		closest = closest[:0:0]
		for id, c := range short {
			if !dead[id] {
				closest = append(closest, c)
			}
		}
		sortByDistance(closest, target)
		closest = closest[:min(K, len(closest))]
		var todo []Contact
		for _, c := range closest {
			if !queried[c.ID] && len(todo) < Alpha {
				todo = append(todo, c)
				queried[c.ID] = true
			}
		}
		if len(todo) == 0 {
			return nil, rec, closest
		}

		// Ask up to Alpha peers at once: one goroutine each, then wait for all.
		results := make([]*Response, len(todo))
		var wg sync.WaitGroup
		for i, c := range todo {
			wg.Add(1)
			go func() {
				defer wg.Done()
				req := Request{Method: "find_node", Target: target}
				if want != "" {
					req = Request{Method: "find_value", Target: target, Want: want}
				}
				if res, err := n.call(c, req); err == nil {
					results[i] = &res
				}
			}()
		}
		wg.Wait()

		for i, c := range todo {
			r := results[i]
			if r == nil {
				dead[c.ID] = true
				continue
			}
			for _, nc := range r.Nodes {
				if _, known := short[nc.ID]; !known && nc.ID != n.ID {
					short[nc.ID] = nc
				}
			}
			if want == "block" && r.Block != nil && hkey(r.Block) == target {
				return r.Block, nil, closest
			}
			if want == "record" && validRecord(target, r.Record, nil) {
				if rec == nil || (r.Record.SignPub == rec.SignPub && r.Record.Seq > rec.Seq) {
					rec = r.Record
				}
			}
		}
	}
}

func (n *Node) bootstrap(seed *Contact) error {
	if seed != nil && seed.ID != n.ID {
		n.mu.Lock()
		n.table.add(*seed)
		n.mu.Unlock()
	}
	n.lookup(n.ID, "")
	return n.putRecord(profileKey(n.ID), makeProfile(n.identity, n.Name))
}

// ----------------------------------------------------------------- blocks

func (n *Node) putBlock(data []byte) (ID, error) {
	key := hkey(data)
	_, _, closest := n.lookup(key, "")
	var stored atomic.Int32
	var wg sync.WaitGroup
	for _, c := range n.targetsLocked(key, closest) {
		if c.ID == n.ID {
			n.mu.Lock()
			n.blocks[key] = data
			n.mu.Unlock()
			stored.Add(1)
			continue
		}
		wg.Add(1)
		go func() {
			defer wg.Done()
			if res, err := n.call(c, Request{Method: "store", Key: key, Value: data}); err == nil && res.OK {
				stored.Add(1)
			}
		}()
	}
	wg.Wait()
	if stored.Load() == 0 {
		return key, fmt.Errorf("%w: no node accepted the block", ErrUnreachable)
	}
	return key, nil
}

func (n *Node) getBlock(key ID) ([]byte, error) {
	block, _, _ := n.lookup(key, "block")
	if block == nil {
		return nil, fmt.Errorf("%w: block %s", ErrNotFound, key.String()[:12])
	}
	return block, nil
}

// ---------------------------------------------------------------- records

func (n *Node) putRecord(key ID, rec *Record) error {
	_, current, closest := n.lookup(key, "record")
	if !validRecord(key, rec, current) {
		return fmt.Errorf("%w: record rejected: name is owned by another key", ErrForbidden)
	}
	accepted := 0
	for _, c := range n.targetsLocked(key, closest) {
		if c.ID == n.ID {
			n.mu.Lock()
			n.records[key] = rec
			n.mu.Unlock()
			accepted++
		} else if res, err := n.call(c, Request{Method: "store_record", Key: key, Record: rec}); err == nil && res.OK {
			accepted++
		}
	}
	if accepted == 0 {
		return fmt.Errorf("%w: record rejected by the network", ErrForbidden)
	}
	return nil
}

func (n *Node) getRecord(key ID) (*Record, error) {
	_, rec, _ := n.lookup(key, "record")
	if rec == nil {
		return nil, fmt.Errorf("%w: record", ErrNotFound)
	}
	return rec, nil
}

// -------------------------------------------------------------- messaging

func (n *Node) findContact(id ID) (Contact, error) {
	n.mu.Lock()
	c, ok := n.table.get(id)
	n.mu.Unlock()
	if ok {
		return c, nil
	}
	rec, err := n.getRecord(profileKey(id))
	if err != nil {
		return Contact{}, err
	}
	boxPub, _ := hex.DecodeString(rec.BoxPub)
	signPub, _ := hex.DecodeString(rec.SignPub)
	return Contact{id, rec.Name, boxPub, signPub}, nil
}

// sendMessage delivers an end-to-end encrypted message: directly when the
// recipient is online, otherwise into mailboxes on the nodes closest to it.
func (n *Node) sendMessage(to ID, text string) (SentMsg, error) {
	dst, err := n.findContact(to)
	if err != nil {
		return SentMsg{}, err
	}
	rawID := make([]byte, 8)
	rand.Read(rawID)
	env := envelope{
		ID: hex.EncodeToString(rawID), From: n.ID.String(), FromName: n.Name, To: to.String(),
		TS: float64(time.Now().UnixNano()) / 1e9, Text: text, SignPub: hex.EncodeToString(n.identity.SignPub),
	}
	env.Sig = hex.EncodeToString(n.identity.Sign(env.signed()))
	plain, _ := json.Marshal(env)
	blob, err := seal(dst.BoxPub, plain)
	if err != nil {
		return SentMsg{}, err
	}
	status := "delivered"
	if _, err := n.call(dst, Request{Method: "deliver", Blob: blob}); err != nil {
		status = "mailboxed"
		_, _, closest := n.lookup(to, "")
		others := []Contact{}
		for _, c := range closest {
			if c.ID != to {
				others = append(others, c)
			}
		}
		held := 0
		for _, c := range n.targetsLocked(to, others) {
			if c.ID == n.ID {
				n.mu.Lock()
				if n.mailboxPutLocked(to, blob) {
					held++
				}
				n.mu.Unlock()
			} else if res, err := n.call(c, Request{Method: "mailbox_put", Recipient: to, Blob: blob}); err == nil && res.OK {
				held++
			}
		}
		if held == 0 {
			return SentMsg{}, fmt.Errorf("%w: no node would hold the message", ErrUnreachable)
		}
	}
	rec := SentMsg{env.ID, dst.Name, text, env.TS, status}
	n.mu.Lock()
	n.sent = append(n.sent, rec)
	n.mu.Unlock()
	n.net.emit("msg", Event{"src": n.Name, "dst": dst.Name, "status": status, "id": env.ID})
	return rec, nil
}

// receiveLocked opens, verifies and files one sealed message.
func (n *Node) receiveLocked(blob []byte, via string) bool {
	plain, err := n.identity.Open(blob)
	if err != nil {
		return false
	}
	var env envelope
	if json.Unmarshal(plain, &env) != nil {
		return false
	}
	signPub, err1 := hex.DecodeString(env.SignPub)
	sig, err2 := hex.DecodeString(env.Sig)
	if err1 != nil || err2 != nil || !verify(signPub, sig, env.signed()) {
		return false
	}
	if nodeIDFor(signPub).String() != env.From || env.To != n.ID.String() {
		return false
	}
	if !n.seen[env.ID] {
		n.seen[env.ID] = true
		n.inbox = append(n.inbox, InboxMsg{env.ID, env.FromName, env.Text, env.TS, via})
		n.net.emit("inbox", Event{"node": n.Name, "src": env.FromName, "via": via, "id": env.ID})
	}
	return true
}

// checkMailbox collects messages left for us while we were offline.
func (n *Node) checkMailbox() int {
	_, _, closest := n.lookup(n.ID, "")
	n.mu.Lock()
	before := len(n.inbox)
	for _, m := range n.mailbox[n.ID] {
		n.receiveLocked(m.blob, "mailbox")
	}
	delete(n.mailbox, n.ID)
	n.mu.Unlock()
	for _, c := range closest {
		res, err := n.call(c, Request{Method: "mailbox_get"})
		if err != nil {
			continue
		}
		n.mu.Lock()
		for _, blob := range res.Items {
			n.receiveLocked(blob, "mailbox")
		}
		n.mu.Unlock()
	}
	n.mu.Lock()
	defer n.mu.Unlock()
	return len(n.inbox) - before
}

// ------------------------------------------------------------ maintenance

// replicate makes sure the Replicas nodes closest to key all hold it.
func (n *Node) replicate(key ID) {
	_, _, closest := n.lookup(key, "")
	n.mu.Lock()
	block, rec := n.blocks[key], n.records[key]
	n.mu.Unlock()
	for _, c := range n.targetsLocked(key, closest) {
		if c.ID == n.ID {
			continue
		}
		have, err := n.call(c, Request{Method: "has", Key: key})
		if err != nil {
			continue
		}
		if block != nil && !have.Has {
			if _, err := n.call(c, Request{Method: "store", Key: key, Value: block}); err == nil {
				n.net.emit("repair", Event{"src": n.Name, "dst": c.Name, "key": key.String()[:10]})
			}
		}
		if rec != nil && have.Seq < rec.Seq {
			n.call(c, Request{Method: "store_record", Key: key, Record: rec})
		}
	}
}

// maintain is one tick: probe stale peers, repair, expire old mailbox items.
func (n *Node) maintain() {
	if !n.online.Load() {
		return
	}
	n.mu.Lock()
	stale := n.table.stalest(2)
	n.mu.Unlock()
	for _, c := range stale {
		n.call(c, Request{Method: "ping"})
	}

	n.mu.Lock()
	var keys []ID
	for key := range n.repair {
		if len(keys) < 6 {
			keys = append(keys, key)
			delete(n.repair, key)
		}
	}
	if len(keys) == 0 && n.rng.Float64() < 0.3 { // slow background sweep as a safety net
		held := make([]ID, 0, len(n.blocks)+len(n.records))
		for key := range n.blocks {
			held = append(held, key)
		}
		for key := range n.records {
			held = append(held, key)
		}
		if len(held) > 0 {
			sort.Slice(held, func(i, j int) bool { return string(held[i][:]) < string(held[j][:]) })
			keys = append(keys, held[n.rng.Intn(len(held))])
		}
	}
	cutoff := time.Now().Add(-mailboxTTL)
	for rid, items := range n.mailbox {
		kept := items[:0]
		for _, m := range items {
			if m.at.After(cutoff) {
				kept = append(kept, m)
			}
		}
		if len(kept) == 0 {
			delete(n.mailbox, rid)
		} else {
			n.mailbox[rid] = kept
		}
	}
	n.mu.Unlock()

	for _, key := range keys {
		if n.online.Load() {
			n.replicate(key)
		}
	}
}

func (n *Node) storedBytes() int {
	total := 0
	for _, b := range n.blocks {
		total += len(b)
	}
	return total
}
