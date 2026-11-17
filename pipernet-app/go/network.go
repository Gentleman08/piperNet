package main

// The simulated wire.  Every virtual node lives in this process; an RPC is a
// method call wrapped in simulated latency, packet loss and timeouts.  Each
// RPC is also published as an event so the dashboard can animate it.

import (
	"errors"
	"math/rand"
	"sync"
	"sync/atomic"
	"time"
)

// ErrUnreachable means the RPC timed out: peer offline, unknown, or packet lost.
var ErrUnreachable = errors.New("unreachable")

// Event is one thing that happened, sent to the dashboard as JSON.
type Event map[string]any

// Request is every RPC a node can receive.  Method picks the handler; each
// handler reads only the fields it needs.
type Request struct {
	Method    string // ping, find_node, find_value, has, store, store_record, deliver, mailbox_put, mailbox_get
	Target    ID
	Want      string // "block" or "record", for find_value
	Key       ID
	Value     []byte
	Record    *Record
	Recipient ID
	Blob      []byte
}

func (r Request) size() int { return 28 + len(r.Value) + len(r.Blob) }

// Response is every RPC reply.
type Response struct {
	OK     bool
	Nodes  []Contact
	Block  []byte
	Record *Record
	Has    bool
	Seq    int64
	Items  [][]byte
}

func (r Response) size() int {
	n := 8 + 80*len(r.Nodes) + len(r.Block)
	for _, it := range r.Items {
		n += len(it)
	}
	return n
}

type Network struct {
	mu     sync.Mutex // guards everything below it
	latLo  int        // milliseconds
	latHi  int
	loss   float64
	rng    *rand.Rand
	nodes  map[ID]*Node
	sinks  []func(Event)
	quiet  atomic.Bool // suppress events while bootstrapping
	rpcs   atomic.Int64
	nbytes atomic.Int64
}

func NewNetwork(latLo, latHi int, loss float64, seed int64) *Network {
	return &Network{latLo: latLo, latHi: latHi, loss: loss, rng: rand.New(rand.NewSource(seed)), nodes: map[ID]*Node{}}
}

func (n *Network) register(node *Node) {
	n.mu.Lock()
	n.nodes[node.ID] = node
	n.mu.Unlock()
}

func (n *Network) emit(kind string, fields Event) {
	if n.quiet.Load() {
		return
	}
	ev := Event{"t": kind, "ts": float64(time.Now().UnixNano()) / 1e9}
	for k, v := range fields {
		ev[k] = v
	}
	n.mu.Lock()
	sinks := n.sinks
	n.mu.Unlock()
	for _, sink := range sinks {
		sink(ev)
	}
}

func (n *Network) setConditions(latLo, latHi int, loss float64) {
	n.mu.Lock()
	n.latLo, n.latHi, n.loss = latLo, latHi, loss
	n.mu.Unlock()
}

func (n *Network) conditions() (latLo, latHi int, loss float64) {
	n.mu.Lock()
	defer n.mu.Unlock()
	return n.latLo, n.latHi, n.loss
}

// rpc carries one request from src to the node with id dst and returns its reply.
func (n *Network) rpc(src *Node, dst ID, req Request) (Response, error) {
	if !src.online.Load() {
		return Response{}, ErrUnreachable
	}
	n.mu.Lock()
	target := n.nodes[dst]
	delay := func() time.Duration {
		if n.latHi <= 0 {
			return 0
		}
		return time.Duration(float64(n.latLo)+n.rng.Float64()*float64(n.latHi-n.latLo)) * time.Millisecond
	}
	out, back := delay(), delay()
	timeout := time.Duration(n.latHi*3) * time.Millisecond
	lost := n.rng.Float64() < n.loss
	n.mu.Unlock()

	ok := target != nil && target.online.Load() && !lost
	n.rpcs.Add(1)
	n.nbytes.Add(int64(req.size()))
	var dstName any
	if target != nil {
		dstName = target.Name
	}
	n.emit("rpc", Event{"src": src.Name, "dst": dstName, "m": req.Method, "ok": ok, "ms": out.Milliseconds() * 2, "n": req.size()})
	if !ok {
		time.Sleep(timeout)
		return Response{}, ErrUnreachable
	}
	time.Sleep(out)
	if !target.online.Load() {
		return Response{}, ErrUnreachable
	}
	res := target.handle(src.Contact, req)
	n.nbytes.Add(int64(res.size()))
	time.Sleep(back)
	return res, nil
}
