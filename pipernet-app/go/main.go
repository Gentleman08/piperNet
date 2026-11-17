// PiperNet in Go.  Run from the repository root:
//
//	go run ./go up
//
// `up` runs the simulation and dashboard.  The other network commands talk to
// a running simulation (Python, Go or Rust: the HTTP API is the same) and the
// compression commands work standalone.
package main

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"io/fs"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
)

const defaultURL = "http://127.0.0.1:8787"

func fail(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "error: "+format+"\n", args...)
	os.Exit(1)
}

// args holds a parsed command line: positional words plus --flags.
type args struct {
	pos  []string
	opts map[string]string
}

// parseArgs accepts flags anywhere (unlike the standard flag package, which
// stops at the first positional word).  Flags named in `switches` take no value.
func parseArgs(argv []string, switches ...string) args {
	a := args{opts: map[string]string{}}
	isSwitch := map[string]bool{}
	for _, s := range switches {
		isSwitch[s] = true
	}
	for i := 0; i < len(argv); i++ {
		word := argv[i]
		if !strings.HasPrefix(word, "-") || word == "-" {
			a.pos = append(a.pos, word)
			continue
		}
		name, value, hasValue := strings.Cut(strings.TrimLeft(word, "-"), "=")
		if name == "o" {
			name = "output"
		}
		switch {
		case isSwitch[name]:
			a.opts[name] = "true"
		case hasValue:
			a.opts[name] = value
		case i+1 < len(argv):
			i++
			a.opts[name] = argv[i]
		default:
			fail("--%s needs a value", name)
		}
	}
	return a
}

func (a args) get(name, fallback string) string {
	if v, ok := a.opts[name]; ok {
		return v
	}
	return fallback
}

func (a args) num(name string, fallback int) int {
	v, err := strconv.Atoi(a.get(name, strconv.Itoa(fallback)))
	if err != nil {
		fail("--%s must be a whole number", name)
	}
	return v
}

func (a args) need(n int, usage string) {
	if len(a.pos) != n {
		fail("usage: pipernet %s", usage)
	}
}

func human(n float64) string {
	for _, unit := range []string{"B", "KB", "MB"} {
		if n < 1024 {
			if unit == "B" {
				return fmt.Sprintf("%.0f B", n)
			}
			return fmt.Sprintf("%.1f %s", n, unit)
		}
		n /= 1024
	}
	return fmt.Sprintf("%.1f GB", n)
}

// --------------------------------------------------------------- API client

type client struct{ base string }

func (c client) do(method, path string, body []byte, ctype string) ([]byte, http.Header) {
	req, err := http.NewRequest(method, strings.TrimRight(c.base, "/")+path, bytes.NewReader(body))
	if err != nil {
		fail("%v", err)
	}
	if ctype != "" {
		req.Header.Set("Content-Type", ctype)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		fail("cannot reach a simulation at %s. Start one with: pipernet up", c.base)
	}
	defer resp.Body.Close()
	data, _ := io.ReadAll(resp.Body)
	if resp.StatusCode >= 400 {
		var e struct{ Error string }
		if json.Unmarshal(data, &e) == nil && e.Error != "" {
			fail("%s", e.Error)
		}
		fail("HTTP %d from %s", resp.StatusCode, path)
	}
	return data, resp.Header
}

func (c client) json(method, path string, send any, into any) {
	var body []byte
	ctype := ""
	if send != nil {
		body, _ = json.Marshal(send)
		ctype = "application/json"
	}
	data, _ := c.do(method, path, body, ctype)
	if err := json.Unmarshal(data, into); err != nil {
		fail("unexpected reply from %s", path)
	}
}

func query(pairs ...string) string {
	q := url.Values{}
	for i := 0; i+1 < len(pairs); i += 2 {
		if pairs[i+1] != "" {
			q.Set(pairs[i], pairs[i+1])
		}
	}
	if len(q) == 0 {
		return ""
	}
	return "?" + q.Encode()
}

// ----------------------------------------------------------------- commands

func cmdUp(a args) {
	lo, hi := 25, 90
	if _, err := fmt.Sscanf(a.get("latency", "25-90"), "%d-%d", &lo, &hi); err != nil || lo < 0 || lo > hi {
		fail("--latency looks like 25-90 (milliseconds, low-high)")
	}
	nodes, port := a.num("nodes", 24), a.num("port", 8787)
	loss, err := strconv.ParseFloat(a.get("loss", "0"), 64)
	if err != nil || loss < 0 || loss > 0.5 {
		fail("--loss must be between 0 and 0.5")
	}
	if nodes < 2 || nodes > 80 {
		fail("--nodes must be between 2 and 80")
	}
	sim := NewSimulation(nodes, int64(a.num("seed", 7)), lo, hi, loss)
	demo := a.get("no-demo", "") == ""
	if err := sim.Start(demo, true); err != nil {
		fail("%v", err)
	}
	srv := NewServer(sim, port, port+1)
	if err := srv.Start(); err != nil {
		fail("cannot listen on ports %d and %d: %v", port, port+1, err)
	}
	fmt.Printf("PiperNet (Go) is up: %d simulated nodes\n", nodes)
	fmt.Printf("Dashboard: http://127.0.0.1:%d\n", srv.Port)
	fmt.Printf("Site gateway: http://127.0.0.1:%d/site/<name>/\n", srv.GatewayPort)
	if demo {
		fmt.Printf("Demo site: http://127.0.0.1:%d/site/welcome/\n", srv.GatewayPort)
	}
	fmt.Println("Press Ctrl+C to stop.")
	stop := make(chan os.Signal, 1)
	signal.Notify(stop, os.Interrupt)
	<-stop // block here until Ctrl+C
	fmt.Println("\nPiperNet stopped.")
}

type stateView struct {
	Nodes []struct {
		Name, ID      string
		Online        bool
		Peers         []string
		Blocks, Bytes int
	}
	Files []struct {
		ID           int
		Name         string
		Size, Stored int
		Replicas     []int
	}
	Sites  []json.RawMessage
	Health struct{ Blocks, Healthy, Degraded, Lost int }
	Net    struct {
		Latency []int `json:"latency_ms"`
		Loss    float64
		Rpcs    int
	}
}

func cmdStatus(c client, a args) {
	var s stateView
	c.json("GET", "/api/state", nil, &s)
	online, stored := 0, 0
	for _, n := range s.Nodes {
		stored += n.Bytes
		if n.Online {
			online++
		}
	}
	fmt.Printf("nodes     %d/%d online\n", online, len(s.Nodes))
	fmt.Printf("blocks    %d (%d healthy, %d degraded, %d lost)\n", s.Health.Blocks, s.Health.Healthy, s.Health.Degraded, s.Health.Lost)
	fmt.Printf("stored    %s across the network\n", human(float64(stored)))
	fmt.Printf("files     %d    sites  %d\n", len(s.Files), len(s.Sites))
	fmt.Printf("network   %d-%d ms, %.0f%% loss, %d RPCs so far\n", s.Net.Latency[0], s.Net.Latency[1], s.Net.Loss*100, s.Net.Rpcs)
}

func cmdNodes(c client, a args) {
	var s stateView
	c.json("GET", "/api/state", nil, &s)
	fmt.Printf("%-12s%-9s%6s%8s%11s  %s\n", "name", "state", "peers", "blocks", "stored", "id")
	for _, n := range s.Nodes {
		state := "online"
		if !n.Online {
			state = "OFFLINE"
		}
		fmt.Printf("%-12s%-9s%6d%8d%11s  %s\n", n.Name, state, len(n.Peers), n.Blocks, human(float64(n.Bytes)), n.ID[:16])
	}
}

func cmdFiles(c client, a args) {
	var s stateView
	c.json("GET", "/api/state", nil, &s)
	fmt.Printf("%3s  %-28s%10s%10s%8s  %s\n", "id", "name", "size", "stored", "chunks", "replicas(min)")
	for _, f := range s.Files {
		lowest := f.Replicas[0]
		for _, r := range f.Replicas {
			lowest = min(lowest, r)
		}
		fmt.Printf("%3d  %-28.27s%10s%10s%8d  %d\n", f.ID, f.Name, human(float64(f.Size)), human(float64(f.Stored)), len(f.Replicas)-1, lowest)
	}
}

func cmdPower(c client, a args, action string) {
	a.need(1, action+" NODE")
	var r struct {
		Name   string
		Online bool
	}
	c.json("POST", "/api/nodes/"+url.PathEscape(a.pos[0])+"/"+action, nil, &r)
	state := "offline"
	if r.Online {
		state = "online"
	}
	fmt.Printf("%s is now %s\n", r.Name, state)
}

func cmdPut(c client, a args) {
	a.need(1, "put FILE [--via NODE]")
	data, err := os.ReadFile(a.pos[0])
	if err != nil {
		fail("no such file: %s", a.pos[0])
	}
	body, _ := c.do("POST", "/api/files"+query("name", filepath.Base(a.pos[0]), "via", a.get("via", "")), data, "application/octet-stream")
	var r struct {
		Name, Via, Link      string
		Size, Stored, Chunks int
	}
	json.Unmarshal(body, &r)
	fmt.Printf("stored %s via %s: %s -> %s (%.2fx) in %d chunk(s)\n", r.Name, r.Via, human(float64(r.Size)), human(float64(r.Stored)), float64(r.Size)/float64(max(r.Stored, 1)), r.Chunks)
	fmt.Println(r.Link)
}

func writeNew(path string, data []byte, force bool) {
	if _, err := os.Stat(path); err == nil && !force {
		fail("%s already exists (use --force to overwrite, or -o to pick another name)", path)
	}
	if err := os.WriteFile(path, data, 0o644); err != nil {
		fail("%v", err)
	}
}

func cmdGet(c client, a args) {
	a.need(1, "get LINK [-o OUT] [--via NODE] [--force]")
	body, _ := json.Marshal(J{"link": a.pos[0], "via": a.get("via", "")})
	data, headers := c.do("POST", "/api/get", body, "application/json")
	name, _ := url.PathUnescape(headers.Get("X-Piper-Name"))
	out := a.get("output", filepath.Base(filepath.FromSlash(name)))
	if out == "" || out == "." {
		out = "download"
	}
	writeNew(out, data, a.get("force", "") != "")
	fmt.Printf("wrote %s (%s)\n", out, human(float64(len(data))))
}

func cmdMsg(c client, a args) {
	a.need(3, `msg FROM TO "text"`)
	var r struct{ To, Status string }
	c.json("POST", "/api/messages", J{"from": a.pos[0], "to": a.pos[1], "text": a.pos[2]}, &r)
	note := "delivered directly"
	if r.Status != "delivered" {
		note = "recipient offline; left in a mailbox on its neighbours"
	}
	fmt.Printf("%s -> %s: %s\n", a.pos[0], r.To, note)
}

func cmdInbox(c client, a args) {
	a.need(1, "inbox NODE")
	var d struct {
		Name  string
		Inbox []InboxMsg
	}
	c.json("GET", "/api/nodes/"+url.PathEscape(a.pos[0]), nil, &d)
	if len(d.Inbox) == 0 {
		fmt.Printf("%s has no messages\n", d.Name)
	}
	for _, m := range d.Inbox {
		fmt.Printf("[%s] %s: %s\n", m.Via, m.From, m.Text)
	}
}

func cmdPublish(c client, a args) {
	a.need(1, "publish DIR --name NAME [--via NODE]")
	root := a.pos[0]
	files := map[string]string{}
	err := filepath.WalkDir(root, func(p string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() {
			return err
		}
		data, err := os.ReadFile(p)
		rel, _ := filepath.Rel(root, p)
		files[filepath.ToSlash(rel)] = base64.StdEncoding.EncodeToString(data)
		return err
	})
	if err != nil || len(files) == 0 {
		fail("%s is not a folder with files in it", root)
	}
	var r struct {
		Name, Via    string
		Files        []string
		Size, Stored int
	}
	c.json("POST", "/api/sites"+query("name", a.get("name", ""), "via", a.get("via", "")), J{"files": files}, &r)
	fmt.Printf("published '%s' via %s: %d file(s), %s -> %s\n", r.Name, r.Via, len(r.Files), human(float64(r.Size)), human(float64(r.Stored)))
	fmt.Printf("browse: %s/site/%s/\n", strings.TrimRight(c.base, "/"), r.Name)
}

func cmdCodec(a args, compress bool) {
	a.need(1, "compress|decompress FILE [-o OUT] [--force]")
	src := a.pos[0]
	data, err := os.ReadFile(src)
	if err != nil {
		fail("no such file: %s", src)
	}
	var out []byte
	dest := src + ".mo"
	if compress {
		out = Compress(data)
	} else {
		if out, err = Decompress(data); err != nil {
			fail("%s: %v", src, err)
		}
		if dest = strings.TrimSuffix(src, ".mo"); dest == src {
			dest = src + ".out"
		}
	}
	dest = a.get("output", dest)
	writeNew(dest, out, a.get("force", "") != "")
	fmt.Printf("%s (%s) -> %s (%s)\n", src, human(float64(len(data))), dest, human(float64(len(out))))
}

func cmdBench(a args) {
	type input struct {
		label string
		data  []byte
	}
	var inputs []input
	for _, p := range a.pos {
		data, err := os.ReadFile(p)
		if err != nil {
			fail("no such file: %s", p)
		}
		inputs = append(inputs, input{p, data[:min(len(data), benchLimit)]})
	}
	if len(inputs) == 0 {
		for _, s := range samples {
			data, label, _ := sample(s.id, 64*1024)
			inputs = append(inputs, input{fmt.Sprintf("sample '%s' (%s)", s.id, label), data})
		}
	}
	for _, in := range inputs {
		if len(in.data) == 0 {
			fmt.Printf("\n%s: empty, skipped\n", in.label)
			continue
		}
		fmt.Printf("\n%s\n%s\n", in.label, formatBench(runBench(in.data), len(in.data)))
	}
}

const usage = `PiperNet (Go): a simulated decentralised internet.

  pipernet up [--nodes 24] [--port 8787] [--seed 7] [--latency 25-90] [--loss 0] [--no-demo]
  pipernet status | nodes | files
  pipernet kill NODE | revive NODE | add [--kind phone]
  pipernet put FILE [--via NODE]        pipernet get LINK [-o OUT] [--via NODE]
  pipernet msg FROM TO "text"           pipernet inbox NODE
  pipernet publish DIR --name NAME      pipernet resolve NAME
  pipernet compress FILE                pipernet decompress FILE.mo
  pipernet bench [FILES...]

Network commands talk to --url (default http://127.0.0.1:8787, or $PIPERNET_URL).`

func main() {
	if len(os.Args) < 2 || os.Args[1] == "-h" || os.Args[1] == "--help" || os.Args[1] == "help" {
		fmt.Println(usage)
		return
	}
	// Flags may come before or after the command, so parse everything first
	// and take the first plain word as the command.
	a := parseArgs(os.Args[1:], "no-demo", "force")
	if len(a.pos) == 0 {
		fail("missing command. Run 'pipernet help' for the list.")
	}
	cmd := a.pos[0]
	a.pos = a.pos[1:]
	base := os.Getenv("PIPERNET_URL")
	if base == "" {
		base = defaultURL
	}
	c := client{a.get("url", base)}
	switch cmd {
	case "up":
		cmdUp(a)
	case "status":
		cmdStatus(c, a)
	case "nodes":
		cmdNodes(c, a)
	case "files":
		cmdFiles(c, a)
	case "kill", "revive":
		cmdPower(c, a, cmd)
	case "add":
		var r struct{ Name string }
		c.json("POST", "/api/nodes", J{"kind": a.get("kind", "")}, &r)
		fmt.Println("joined:", r.Name)
	case "put":
		cmdPut(c, a)
	case "get":
		cmdGet(c, a)
	case "msg":
		cmdMsg(c, a)
	case "inbox":
		cmdInbox(c, a)
	case "publish":
		cmdPublish(c, a)
	case "resolve":
		a.need(1, "resolve NAME")
		var r struct{ Link string }
		c.json("GET", "/api/resolve"+query("name", a.pos[0]), nil, &r)
		fmt.Println(r.Link)
	case "compress", "decompress":
		cmdCodec(a, cmd == "compress")
	case "bench":
		cmdBench(a)
	default:
		fail("unknown command '%s'. Run 'pipernet help' for the list.", cmd)
	}
}
