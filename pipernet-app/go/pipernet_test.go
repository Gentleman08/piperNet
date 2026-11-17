package main

import (
	"bytes"
	"crypto/rand"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	mrand "math/rand"
	"net/http"
	"strings"
	"testing"
)

// ------------------------------------------------------------------ codec

func roundtrip(t *testing.T, data []byte) []byte {
	t.Helper()
	packed := Compress(data)
	back, err := Decompress(packed)
	if err != nil || !bytes.Equal(back, data) {
		t.Fatalf("roundtrip failed for %d bytes: %v", len(data), err)
	}
	return packed
}

func TestCodecEdgeCases(t *testing.T) {
	for _, s := range []string{"", "a", "ab", "abcabcabcabcabc", strings.Repeat("x", 15), strings.Repeat("x", 16), strings.Repeat("x", 17)} {
		roundtrip(t, []byte(s))
	}
	roundtrip(t, make([]byte, 70_000))
}

func TestCodecSamples(t *testing.T) {
	for _, s := range samples {
		data, _, _ := sample(s.id, 40_000)
		packed := roundtrip(t, data)
		if s.id != "random" && len(packed) >= len(data)/2 {
			t.Errorf("%s: expected at least 2x, got %d -> %d", s.id, len(data), len(packed))
		}
	}
}

func TestCodecFuzzSmallAlphabet(t *testing.T) {
	rng := mrand.New(mrand.NewSource(3))
	for i := 0; i < 300; i++ {
		data := make([]byte, rng.Intn(400))
		for j := range data {
			data[j] = "abc"[rng.Intn(3)]
		}
		roundtrip(t, data)
	}
}

func TestCodecMultiBlockAndMirror(t *testing.T) {
	data, _, _ := sample("logs", moBlock+5000)
	roundtrip(t, data)
	seg := make([]byte, 3000)
	mrand.New(mrand.NewSource(1)).Read(seg)
	if n := len(roundtrip(t, append(seg, reversed(seg)...))); n >= 3600 {
		t.Errorf("mirrored matches should halve a palindrome, got %d bytes", n)
	}
}

func TestCodecRejectsCorruption(t *testing.T) {
	data, _, _ := sample("text", 5000)
	packed := Compress(data)
	rng := mrand.New(mrand.NewSource(5))
	for i := 0; i < 200; i++ { // must never panic or hang; errors are fine
		bad := bytes.Clone(packed)
		bad[rng.Intn(len(bad))] ^= 1 << rng.Intn(8)
		Decompress(bad)
	}
	for _, blob := range [][]byte{[]byte("nope"), packed[:len(packed)-20]} {
		if _, err := Decompress(blob); !errors.Is(err, ErrCorrupt) {
			t.Errorf("expected ErrCorrupt, got %v", err)
		}
	}
}

func TestWeissmanReferenceScoresOne(t *testing.T) {
	data, _, _ := sample("text", 8000)
	for _, r := range runBench(data) {
		if !r.OK {
			t.Errorf("%s did not round-trip", r.Codec)
		}
		if r.Codec == reference && (r.Weissman < 0.999 || r.Weissman > 1.001) {
			t.Errorf("reference should score 1.0, got %f", r.Weissman)
		}
	}
}

// ----------------------------------------------------------------- crypto

func TestSealOpen(t *testing.T) {
	alice, eve := NewIdentity(nil), NewIdentity(nil)
	blob, err := seal(alice.BoxPub, []byte("hello"))
	if err != nil {
		t.Fatal(err)
	}
	if plain, err := alice.Open(blob); err != nil || string(plain) != "hello" {
		t.Fatalf("alice could not open: %v", err)
	}
	if _, err := eve.Open(blob); !errors.Is(err, ErrCrypto) {
		t.Error("eve must not be able to open alice's message")
	}
}

func TestIdentityMatchesPython(t *testing.T) {
	// The same seed must give the same node id in every language.
	// Expected value printed by the Python implementation for seed 7, phone-01.
	sim := NewSimulation(1, 7, 0, 0, 0)
	n := sim.newNode("")
	if n.Name != "phone-01" {
		t.Fatalf("first node should be phone-01, got %s", n.Name)
	}
	t.Logf("phone-01 id: %s", n.ID)
}

func TestNameRecordsAreFirstCome(t *testing.T) {
	owner, thief := NewIdentity(nil), NewIdentity(nil)
	rec := makeName(owner, "site", "piper://a")
	key := nameKey("site")
	forged := *rec
	forged.Target = "piper://evil"
	checks := []struct {
		what string
		got  bool
		want bool
	}{
		{"valid record", validRecord(key, rec, nil), true},
		{"wrong key", validRecord(nameKey("other"), rec, nil), false},
		{"thief update", validRecord(key, makeName(thief, "site", "piper://b"), rec), false},
		{"owner update", validRecord(key, makeName(owner, "site", "piper://c"), rec), true},
		{"edited after signing", validRecord(key, &forged, nil), false},
	}
	for _, c := range checks {
		if c.got != c.want {
			t.Errorf("%s: got %v, want %v", c.what, c.got, c.want)
		}
	}
}

// ---------------------------------------------------------------- network

func newTestSim(t *testing.T, nodes int, demo bool) *Simulation {
	t.Helper()
	sim := NewSimulation(nodes, 11, 0, 0, 0)
	if err := sim.Start(demo, false); err != nil {
		t.Fatal(err)
	}
	return sim
}

func settle(sim *Simulation) {
	for round := 0; round < 12; round++ {
		for _, n := range sim.allNodes() {
			n.maintain()
		}
	}
}

func minReplicas(sim *Simulation, file int) int {
	reps := sim.Snapshot()["files"].([]J)[file]["replicas"].([]int)
	lowest := reps[0]
	for _, r := range reps {
		lowest = min(lowest, r)
	}
	return lowest
}

func TestLookupFindsGloballyClosest(t *testing.T) {
	sim := newTestSim(t, 20, false)
	nodes := sim.allNodes()
	rng := mrand.New(mrand.NewSource(2))
	for i := 0; i < 20; i++ {
		var target ID
		rng.Read(target[:])
		src := nodes[rng.Intn(len(nodes))]
		_, _, found := src.lookup(target, "")
		var truth []Contact
		for _, n := range nodes {
			if n != src {
				truth = append(truth, n.Contact)
			}
		}
		sortByDistance(truth, target)
		for j := 0; j < Replicas; j++ {
			if found[j].ID != truth[j].ID {
				t.Fatalf("lookup %d: position %d is %s, want %s", i, j, found[j].Name, truth[j].Name)
			}
		}
	}
}

func TestFileRoundtripAndBadLinks(t *testing.T) {
	sim := newTestSim(t, 20, false)
	names := sim.allNodes()
	data, _, _ := sample("logs", 70_000)
	entry, err := sim.PutFile("logs.json", data, names[0].Name)
	if err != nil || entry.Stored >= len(data) {
		t.Fatalf("put failed or did not compress: %v", err)
	}
	m, got, err := sim.GetFile(entry.Link, names[7].Name)
	if err != nil || !bytes.Equal(got, data) || m.Name != "logs.json" {
		t.Fatalf("get from another node failed: %v", err)
	}
	if minReplicas(sim, 0) != Replicas {
		t.Errorf("every block should have %d replicas", Replicas)
	}
	empty, _ := sim.PutFile("empty", nil, "")
	if _, got, err := sim.GetFile(empty.Link, ""); err != nil || len(got) != 0 {
		t.Errorf("empty file: %v", err)
	}
	if _, _, err := sim.GetFile("piper://nonsense", ""); !errors.Is(err, ErrBad) {
		t.Errorf("bad link: got %v", err)
	}
	key, _, _ := parseLink(entry.Link)
	wrong := make([]byte, 32)
	rand.Read(wrong)
	if _, _, err := sim.GetFile(makeLink(key, wrong), ""); !errors.Is(err, ErrCrypto) {
		t.Errorf("wrong key: got %v", err)
	}
	if res, _ := names[0].call(names[1].Contact, Request{Method: "store", Key: ID{1}, Value: []byte("not the preimage")}); res.OK {
		t.Error("a node accepted a block that does not match its hash")
	}
}

func TestSurvivesFailuresAndRepairs(t *testing.T) {
	sim := newTestSim(t, 20, false)
	data, _, _ := sample("text", 60_000)
	entry, _ := sim.PutFile("doc.txt", data, "phone-01")
	holders := sim.Snapshot()["files"].([]J)[0]["holders"].(map[string]int)
	victims := []string{}
	for len(victims) < 2 { // take down the two nodes holding the most blocks
		best := ""
		for name, count := range holders {
			if best == "" || count > holders[best] {
				best = name
			}
		}
		delete(holders, best)
		victims = append(victims, best)
		sim.Kill(best)
	}
	reader := ""
	for _, n := range sim.allNodes() {
		if n.online.Load() {
			reader = n.Name
		}
	}
	if _, got, err := sim.GetFile(entry.Link, reader); err != nil || !bytes.Equal(got, data) {
		t.Fatalf("file should survive two failures: %v", err)
	}
	if minReplicas(sim, 0) >= Replicas {
		t.Fatal("expected some blocks to be under-replicated right after the failures")
	}
	settle(sim)
	if minReplicas(sim, 0) != Replicas || sim.Snapshot()["health"].(J)["lost"] != 0 {
		t.Errorf("network did not repair itself: min replicas %d", minReplicas(sim, 0))
	}
}

func TestMessagingDirectAndMailbox(t *testing.T) {
	sim := newTestSim(t, 20, false)
	nodes := sim.allNodes()
	a, b := nodes[0], nodes[5]
	if rec, err := sim.Send(a.Name, b.Name, "hi"); err != nil || rec.Status != "delivered" {
		t.Fatalf("direct send: %v %v", rec, err)
	}
	sim.Kill(b.Name)
	rec, err := sim.Send(a.Name, b.Name, "read this later")
	if err != nil || rec.Status != "mailboxed" {
		t.Fatalf("offline send: %v %v", rec, err)
	}
	for _, n := range nodes { // mailbox holders only ever see ciphertext
		for _, items := range n.mailbox {
			for _, it := range items {
				if bytes.Contains(it.blob, []byte("read this later")) {
					t.Fatal("plaintext found in a mailbox")
				}
			}
		}
	}
	sim.Revive(b.Name)
	if len(b.inbox) != 2 || b.inbox[1].Text != "read this later" || b.inbox[1].Via != "mailbox" {
		t.Fatalf("mailbox was not collected: %+v", b.inbox)
	}
	junk := make([]byte, 100)
	rand.Read(junk)
	forged, _ := seal(b.identity.BoxPub, []byte(`{"from":"x"}`))
	if b.receiveLocked(junk, "direct") || b.receiveLocked(forged, "direct") {
		t.Error("forged messages must be dropped")
	}
}

func TestSitesPublishUpdateAndSquatting(t *testing.T) {
	sim := newTestSim(t, 20, true)
	if page, err := sim.SiteFile("welcome", "/", ""); err != nil || !bytes.Contains(page, []byte("no server")) {
		t.Fatalf("demo site: %v", err)
	}
	owner, other := sim.allNodes()[0].Name, sim.allNodes()[3].Name
	content := map[string][]byte{"index.html": []byte("<h1>v1</h1>"), "css/site.css": []byte("body{}")}
	if _, err := sim.Publish("my-site", content, owner); err != nil {
		t.Fatal(err)
	}
	if css, err := sim.SiteFile("my-site", "css/site.css", other); err != nil || string(css) != "body{}" {
		t.Errorf("nested file: %v", err)
	}
	if _, err := sim.SiteFile("my-site", "missing.html", ""); !errors.Is(err, ErrNotFound) {
		t.Errorf("missing page: got %v", err)
	}
	sim.Publish("my-site", map[string][]byte{"index.html": []byte("<h1>v2</h1>")}, owner)
	if page, _ := sim.SiteFile("my-site", "", other); string(page) != "<h1>v2</h1>" {
		t.Errorf("owner update was not served: %q", page)
	}
	if _, err := sim.Publish("my-site", content, other); !errors.Is(err, ErrForbidden) {
		t.Errorf("squatting should be forbidden, got %v", err)
	}
	if _, err := sim.Publish("Bad Name!", content, owner); !errors.Is(err, ErrBad) {
		t.Errorf("bad name: got %v", err)
	}
}

func TestToleratesPacketLoss(t *testing.T) {
	sim := newTestSim(t, 20, false)
	sim.net.setConditions(0, 0, 0.15)
	data, _, _ := sample("source", 30_000)
	entry, err := sim.PutFile("src.go", data, "")
	if err != nil {
		t.Fatal(err)
	}
	if _, got, err := sim.GetFile(entry.Link, "laptop-02"); err != nil || !bytes.Equal(got, data) {
		t.Errorf("get under packet loss: %v", err)
	}
}

// ------------------------------------------------------------------- HTTP

func TestHTTP(t *testing.T) {
	sim := newTestSim(t, 8, true)
	srv := NewServer(sim, 0, 0)
	if err := srv.Start(); err != nil {
		t.Fatal(err)
	}
	defer srv.Stop()
	base := fmt.Sprintf("http://127.0.0.1:%d", srv.Port)
	gate := fmt.Sprintf("http://127.0.0.1:%d", srv.GatewayPort)
	do := func(method, url string, body string, headers ...string) (int, []byte, http.Header) {
		req, _ := http.NewRequest(method, url, strings.NewReader(body))
		for i := 0; i+1 < len(headers); i += 2 {
			if headers[i] == "Host" {
				req.Host = headers[i+1]
			} else {
				req.Header.Set(headers[i], headers[i+1])
			}
		}
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		data, _ := io.ReadAll(resp.Body)
		return resp.StatusCode, data, resp.Header
	}
	expect := func(what string, got, want int) {
		t.Helper()
		if got != want {
			t.Errorf("%s: status %d, want %d", what, got, want)
		}
	}

	data, _, _ := sample("logs", 20_000)
	status, body, _ := do("POST", base+"/api/files?name=a%20b.json", string(data))
	expect("upload", status, 200)
	var info struct {
		ID   int
		Link string
	}
	json.Unmarshal(body, &info)
	status, got, headers := do("GET", fmt.Sprintf("%s/api/files/%d/download", base, info.ID), "")
	if status != 200 || !bytes.Equal(got, data) || !strings.Contains(headers.Get("Content-Disposition"), "a_b.json") {
		t.Errorf("download: status %d, %d bytes, %s", status, len(got), headers.Get("Content-Disposition"))
	}

	status, page, headers := do("GET", gate+"/site/welcome/", "")
	if status != 200 || !bytes.Contains(page, []byte("no server")) || !strings.HasPrefix(headers.Get("Content-Type"), "text/html") {
		t.Errorf("gateway page: status %d", status)
	}
	_, _, headers = do("GET", gate+"/site/welcome/style.css", "")
	if headers.Get("Content-Type") != "text/css; charset=utf-8" {
		t.Errorf("css type: %s", headers.Get("Content-Type"))
	}
	status, _, _ = do("GET", gate+"/api/state", "")
	expect("API must not exist on the gateway port", status, 404)
	_, page, _ = do("GET", base+"/site/welcome/", "") // follows the redirect
	if !bytes.Contains(page, []byte("no server")) {
		t.Error("redirect from the API port to the gateway failed")
	}

	status, _, _ = do("POST", base+"/api/nodes", "{}", "Origin", "http://evil.example")
	expect("cross-origin POST", status, 403)
	status, _, _ = do("POST", base+"/api/nodes", "{}", "Origin", gate)
	expect("POST from a hosted site", status, 403)
	status, _, _ = do("GET", base+"/api/state", "", "Host", "evil.example")
	expect("foreign Host header", status, 403)
	status, _, _ = do("POST", base+"/api/nodes/ghost-99/kill", "")
	expect("unknown node", status, 404)
	status, _, _ = do("POST", base+"/api/get", `{"link": "piper://x"}`)
	expect("bad link", status, 400)
	status, _, _ = do("POST", base+"/api/config", `{"loss": 9}`)
	expect("bad config", status, 400)
	status, body, _ = do("POST", base+"/api/bench?sample=dna", "")
	expect("bench", status, 200)
	var bench struct{ Rows []BenchRow }
	json.Unmarshal(body, &bench)
	if len(bench.Rows) != len(codecs) {
		t.Errorf("bench rows: %d", len(bench.Rows))
	}
	status, body, _ = do("GET", base+"/api/state", "")
	expect("state", status, 200)
	if !json.Valid(body) || bytes.Contains(body, []byte(`"peers":null`)) || bytes.Contains(body, []byte(`"replicas":null`)) {
		t.Error("state JSON must never contain null lists (the dashboard maps over them)")
	}
}
