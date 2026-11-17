package main

// The simulation: a fleet of virtual nodes plus a god's-eye view of them.

import (
	"context"
	"crypto/sha256"
	"fmt"
	"io/fs"
	mrand "math/rand"
	"strings"
	"sync"
	"time"

	assets "pipernet"
)

// New nodes take the next kind from this fixed cycle, so the Python, Go and
// Rust versions build the exact same network from the same seed.
var kindCycle = strings.Fields("phone fridge laptop phone fridge server phone laptop fridge phone " +
	"laptop phone fridge laptop phone fridge server phone laptop fridge")

var kindNames = []string{"fridge", "laptop", "phone", "server"}

const tick = 2 * time.Second

// J is shorthand for a JSON object.
type J = map[string]any

type FileEntry struct {
	FileInfo
	ID  int     `json:"id"`
	Via string  `json:"via"`
	TS  float64 `json:"ts"`
}

type SiteEntry struct {
	SiteInfo
	Via string `json:"via"`
}

type Simulation struct {
	net         *Network
	seed        int64
	initial     int
	GatewayPort int

	mu        sync.Mutex // guards the fields below
	nodes     map[string]*Node
	order     []*Node // nodes in creation order
	counts    map[string]int
	files     []FileEntry
	sites     map[string]SiteEntry
	siteOrder []string
	siteCache map[string]cachedIndex
	fileSeq   int
	cancel    map[string]context.CancelFunc

	evMu sync.Mutex // guards subscribers and the log; never held with mu
	subs map[chan Event]bool
	log  []Event
}

type cachedIndex struct {
	until time.Time
	index map[string]string
}

func NewSimulation(nodes int, seed int64, latLo, latHi int, loss float64) *Simulation {
	s := &Simulation{
		net: NewNetwork(latLo, latHi, loss, seed), seed: seed, initial: nodes,
		nodes: map[string]*Node{}, counts: map[string]int{}, files: []FileEntry{}, sites: map[string]SiteEntry{},
		siteCache: map[string]cachedIndex{}, cancel: map[string]context.CancelFunc{}, subs: map[chan Event]bool{},
	}
	s.net.sinks = append(s.net.sinks, s.onEvent)
	return s
}

// ----------------------------------------------------------------- events

func (s *Simulation) onEvent(ev Event) {
	s.evMu.Lock()
	defer s.evMu.Unlock()
	if ev["t"] != "rpc" {
		s.log = append(s.log, ev)
		if len(s.log) > 200 {
			s.log = s.log[len(s.log)-200:]
		}
	}
	for ch := range s.subs {
		select {
		case ch <- ev:
		default: // subscriber is not keeping up: drop rather than block the network
		}
	}
}

func (s *Simulation) subscribe() chan Event {
	ch := make(chan Event, 5000)
	s.evMu.Lock()
	s.subs[ch] = true
	s.evMu.Unlock()
	return ch
}

func (s *Simulation) unsubscribe(ch chan Event) {
	s.evMu.Lock()
	delete(s.subs, ch)
	s.evMu.Unlock()
}

func (s *Simulation) logSnapshot() []Event {
	s.evMu.Lock()
	defer s.evMu.Unlock()
	return append([]Event{}, s.log...)
}

func (s *Simulation) say(text string) { s.net.emit("log", Event{"text": text}) }

// ------------------------------------------------------------------ nodes

func (s *Simulation) node(name string) (*Node, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if n, ok := s.nodes[name]; ok {
		return n, nil
	}
	return nil, fmt.Errorf("%w: no node named '%s'", ErrNotFound, name)
}

// pick returns the named node, or any online node when name is empty.
func (s *Simulation) pick(name string) (*Node, error) {
	if name != "" {
		n, err := s.node(name)
		if err != nil {
			return nil, err
		}
		if !n.online.Load() {
			return nil, fmt.Errorf("%w: %s is offline", ErrNotFound, name)
		}
		return n, nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, n := range s.order {
		if n.online.Load() {
			return n, nil
		}
	}
	return nil, fmt.Errorf("%w: every node is offline", ErrNotFound)
}

func (s *Simulation) newNode(kind string) *Node {
	s.mu.Lock()
	defer s.mu.Unlock()
	valid := false
	for _, k := range kindNames {
		valid = valid || k == kind
	}
	if !valid {
		kind = kindCycle[len(s.order)%len(kindCycle)]
	}
	s.counts[kind]++
	name := fmt.Sprintf("%s-%02d", kind, s.counts[kind])
	seed := sha256.Sum256([]byte(fmt.Sprintf("%d:%s", s.seed, name)))
	n := NewNode(s.net, name, kind, seed[:])
	s.nodes[name] = n
	s.order = append(s.order, n)
	return n
}

func (s *Simulation) onlineContact(exclude *Node) *Contact {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, n := range s.order {
		if n != exclude && n.online.Load() {
			return &n.Contact
		}
	}
	return nil
}

func (s *Simulation) allNodes() []*Node {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]*Node{}, s.order...)
}

// maintainLoop is one goroutine per node, ticking until its context is cancelled.
func (s *Simulation) maintainLoop(ctx context.Context, n *Node) {
	rng := mrand.New(mrand.NewSource(int64(n.ID[2])<<8 | int64(n.ID[3])))
	for {
		select {
		case <-ctx.Done():
			return
		case <-time.After(time.Duration(float64(tick) * (0.7 + 0.6*rng.Float64()))):
			n.maintain()
		}
	}
}

func (s *Simulation) startMaintenance(n *Node) {
	ctx, cancel := context.WithCancel(context.Background())
	s.mu.Lock()
	s.cancel[n.Name] = cancel
	s.mu.Unlock()
	go s.maintainLoop(ctx, n)
}

// Start builds the network instantly and silently, then switches on latency.
func (s *Simulation) Start(demo, maintain bool) error {
	lo, hi, loss := s.net.conditions()
	s.net.setConditions(0, 0, loss)
	s.net.quiet.Store(true)
	for i := 0; i < s.initial; i++ {
		n := s.newNode("")
		if err := n.bootstrap(s.onlineContact(n)); err != nil {
			return err
		}
	}
	rng := mrand.New(mrand.NewSource(s.seed))
	for _, n := range s.allNodes() { // second pass fills out routing tables
		var target ID
		rng.Read(target[:])
		n.lookup(target, "")
	}
	if demo {
		if err := s.seedDemo(); err != nil {
			return err
		}
	}
	s.net.setConditions(lo, hi, loss)
	s.net.quiet.Store(false)
	if maintain {
		for _, n := range s.allNodes() {
			s.startMaintenance(n)
		}
	}
	s.say(fmt.Sprintf("PiperNet is up: %d nodes", s.initial))
	return nil
}

func (s *Simulation) Stop() {
	s.mu.Lock()
	defer s.mu.Unlock()
	for name, cancel := range s.cancel {
		cancel()
		delete(s.cancel, name)
	}
}

func (s *Simulation) seedDemo() error {
	nodes := s.allNodes()
	content := map[string][]byte{}
	fs.WalkDir(assets.DemoSite, assets.DemoSiteRoot, func(path string, d fs.DirEntry, err error) error {
		if err == nil && !d.IsDir() {
			data, _ := assets.DemoSite.ReadFile(path)
			content[strings.TrimPrefix(path, assets.DemoSiteRoot+"/")] = data
		}
		return nil
	})
	if _, err := s.Publish("welcome", content, nodes[0].Name); err != nil {
		return err
	}
	text, _, _ := sample("text", 48_000)
	if _, err := s.PutFile("manifesto.txt", text, nodes[1%len(nodes)].Name); err != nil {
		return err
	}
	if len(nodes) >= 4 {
		if _, err := s.Send(nodes[2].Name, nodes[3].Name, "Is this thing on?"); err != nil {
			return err
		}
		if _, err := s.Send(nodes[3].Name, nodes[2].Name, "Loud and clear. No servers involved."); err != nil {
			return err
		}
	}
	return nil
}

func (s *Simulation) AddNode(kind string) (*Node, error) {
	n := s.newNode(kind)
	if err := n.bootstrap(s.onlineContact(n)); err != nil {
		return nil, err
	}
	s.startMaintenance(n)
	s.net.emit("node", Event{"node": n.Name, "state": "joined"})
	return n, nil
}

func (s *Simulation) Kill(name string) error {
	n, err := s.node(name)
	if err != nil {
		return err
	}
	if n.online.CompareAndSwap(true, false) {
		s.net.emit("node", Event{"node": name, "state": "offline"})
	}
	return nil
}

func (s *Simulation) Revive(name string) error {
	n, err := s.node(name)
	if err != nil {
		return err
	}
	if !n.online.CompareAndSwap(false, true) {
		return nil
	}
	s.net.emit("node", Event{"node": name, "state": "online"})
	n.bootstrap(s.onlineContact(n))
	if got := n.checkMailbox(); got > 0 {
		s.say(fmt.Sprintf("%s collected %d message(s) from its mailbox", name, got))
	}
	return nil
}

// ------------------------------------------------------------------ files

func (s *Simulation) PutFile(name string, data []byte, via string) (FileEntry, error) {
	node, err := s.pick(via)
	if err != nil {
		return FileEntry{}, err
	}
	info, err := putFile(node, name, data)
	if err != nil {
		return FileEntry{}, err
	}
	s.mu.Lock()
	s.fileSeq++
	entry := FileEntry{info, s.fileSeq, node.Name, float64(time.Now().UnixNano()) / 1e9}
	s.files = append(s.files, entry)
	s.mu.Unlock()
	s.net.emit("file", Event{"name": name, "via": node.Name, "size": info.Size, "stored": info.Stored})
	return entry, nil
}

func (s *Simulation) GetFile(link, via string) (manifest, []byte, error) {
	node, err := s.pick(via)
	if err != nil {
		return manifest{}, nil, err
	}
	return getFile(node, link)
}

func (s *Simulation) File(id int) (FileEntry, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, f := range s.files {
		if f.ID == id {
			return f, nil
		}
	}
	return FileEntry{}, fmt.Errorf("%w: no file with id %d", ErrNotFound, id)
}

// --------------------------------------------------------------- messages

func (s *Simulation) Send(src, dst, text string) (SentMsg, error) {
	from, err := s.pick(src)
	if err != nil {
		return SentMsg{}, err
	}
	to, err := s.node(dst)
	if err != nil {
		return SentMsg{}, err
	}
	return from.sendMessage(to.ID, text)
}

func (s *Simulation) Messages() []J {
	nodes := s.allNodes()
	received := map[string]string{}
	for _, n := range nodes {
		n.mu.Lock()
		for _, m := range n.inbox {
			received[n.Name+"/"+m.ID] = m.Via
		}
		n.mu.Unlock()
	}
	out := []J{}
	for _, n := range nodes {
		n.mu.Lock()
		for _, m := range n.sent {
			row := J{"id": m.ID, "to": m.To, "text": m.Text, "ts": m.TS, "status": m.Status, "from": n.Name, "received": nil}
			if via, ok := received[m.To+"/"+m.ID]; ok {
				row["received"] = via
			}
			out = append(out, row)
		}
		n.mu.Unlock()
	}
	sortBy(out, func(a, b J) bool { return a["ts"].(float64) < b["ts"].(float64) })
	return out[max(0, len(out)-200):]
}

// ------------------------------------------------------------------ sites

func (s *Simulation) Publish(name string, content map[string][]byte, via string) (SiteEntry, error) {
	node, err := s.pick(via)
	if err != nil {
		return SiteEntry{}, err
	}
	info, err := publishSite(node, name, content)
	if err != nil {
		return SiteEntry{}, err
	}
	entry := SiteEntry{info, node.Name}
	s.mu.Lock()
	if _, exists := s.sites[info.Name]; !exists {
		s.siteOrder = append(s.siteOrder, info.Name)
	}
	s.sites[info.Name] = entry
	delete(s.siteCache, info.Name)
	s.mu.Unlock()
	s.net.emit("site", Event{"name": info.Name, "via": node.Name, "files": len(info.Files)})
	return entry, nil
}

// SiteFile is the gateway fetch: resolve the name and pull one file off the network.
func (s *Simulation) SiteFile(name, path, via string) ([]byte, error) {
	node, err := s.pick(via)
	if err != nil {
		return nil, err
	}
	s.mu.Lock()
	cached, ok := s.siteCache[name]
	s.mu.Unlock()
	if !ok || time.Now().After(cached.until) {
		link, err := resolveSite(node, name)
		if err != nil {
			return nil, err
		}
		index, err := loadIndex(node, link)
		if err != nil {
			return nil, err
		}
		cached = cachedIndex{time.Now().Add(10 * time.Second), index}
		s.mu.Lock()
		s.siteCache[name] = cached
		s.mu.Unlock()
	}
	return fetchSiteFile(node, cached.index, path)
}

// --------------------------------------------------------------- snapshot

// Snapshot is the whole network state as JSON, for the dashboard.
func (s *Simulation) Snapshot() J {
	holders := map[string][]string{}
	online := map[string]bool{}
	nodes := []J{}
	for _, n := range s.allNodes() {
		n.mu.Lock()
		for key := range n.blocks {
			holders[key.String()] = append(holders[key.String()], n.Name)
		}
		peers := []string{}
		for _, c := range n.table.all() {
			peers = append(peers, c.Name)
		}
		mailbox := 0
		for _, items := range n.mailbox {
			mailbox += len(items)
		}
		isOnline := n.online.Load()
		online[n.Name] = isOnline
		nodes = append(nodes, J{
			"name": n.Name, "kind": n.Kind, "id": n.ID.String(), "online": isOnline, "peers": peers,
			"blocks": len(n.blocks), "bytes": n.storedBytes(), "records": len(n.records),
			"inbox": len(n.inbox), "mailbox": mailbox,
		})
		n.mu.Unlock()
	}
	live := func(block string) int {
		c := 0
		for _, h := range holders[block] {
			if online[h] {
				c++
			}
		}
		return c
	}
	placement := func(row J, blocks []string) J {
		reps, held := []int{}, map[string]int{}
		for _, b := range blocks {
			reps = append(reps, live(b))
			for _, h := range holders[b] {
				held[h]++
			}
		}
		row["replicas"], row["holders"] = reps, held
		return row
	}
	numOnline := 0
	for _, on := range online {
		if on {
			numOnline++
		}
	}
	want := max(1, min(Replicas, numOnline))
	health := J{"blocks": len(holders), "healthy": 0, "degraded": 0, "lost": 0}
	for block := range holders {
		switch r := live(block); {
		case r >= want:
			health["healthy"] = health["healthy"].(int) + 1
		case r > 0:
			health["degraded"] = health["degraded"].(int) + 1
		default:
			health["lost"] = health["lost"].(int) + 1
		}
	}

	s.mu.Lock()
	files, sites := []J{}, []J{}
	for _, f := range s.files {
		files = append(files, placement(J{"id": f.ID, "name": f.Name, "size": f.Size, "stored": f.Stored, "via": f.Via, "ts": f.TS}, f.Blocks))
	}
	for _, name := range s.siteOrder {
		e := s.sites[name]
		sites = append(sites, placement(J{"name": e.Name, "files": e.Files, "size": e.Size, "stored": e.Stored, "via": e.Via}, e.Blocks))
	}
	s.mu.Unlock()

	lo, hi, loss := s.net.conditions()
	return J{
		"nodes": nodes, "files": files, "sites": sites, "health": health,
		"net":    J{"latency_ms": []int{lo, hi}, "loss": loss, "rpcs": s.net.rpcs.Load(), "bytes": s.net.nbytes.Load()},
		"config": J{"k": K, "replicas": Replicas, "chunk": chunkSize, "kinds": kindNames, "gateway_port": s.GatewayPort},
	}
}
