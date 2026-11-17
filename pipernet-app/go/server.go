package main

// Local HTTP server: dashboard, JSON API, live event stream and site gateway.
//
// Two ports are opened, both on loopback only.  The dashboard and API live on
// one; hosted sites are served from the other, so a hosted page is a
// different web origin and cannot read or drive the API.

import (
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"mime"
	"net"
	"net/http"
	"net/url"
	"path"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"time"

	assets "pipernet"
)

const maxBody = 32 << 20

func sortBy[T any](s []T, less func(a, b T) bool) {
	sort.Slice(s, func(i, j int) bool { return less(s[i], s[j]) })
}

type Server struct {
	sim         *Simulation
	Port        int
	GatewayPort int
	servers     []*http.Server
}

// handler is an http handler that may fail; wrap() turns the error into a
// JSON response with the right status code.
type handler func(w http.ResponseWriter, r *http.Request) error

func statusFor(err error) int {
	switch {
	case errors.Is(err, ErrNotFound):
		return http.StatusNotFound
	case errors.Is(err, ErrForbidden):
		return http.StatusForbidden
	case errors.Is(err, ErrCrypto):
		return http.StatusUnprocessableEntity
	case errors.Is(err, ErrUnreachable):
		return http.StatusServiceUnavailable
	case errors.Is(err, ErrBad), errors.Is(err, ErrCorrupt):
		return http.StatusBadRequest
	}
	var tooBig *http.MaxBytesError
	if errors.As(err, &tooBig) {
		return http.StatusRequestEntityTooLarge
	}
	return http.StatusInternalServerError
}

func errText(err error) string {
	// Sentinel errors are wrapped as "kind: detail"; show only the detail.
	for _, e := range []error{ErrNotFound, ErrForbidden, ErrCrypto, ErrUnreachable, ErrBad} {
		if errors.Is(err, e) {
			return strings.TrimPrefix(err.Error(), e.Error()+": ")
		}
	}
	return err.Error()
}

func writeJSON(w http.ResponseWriter, status int, v any) error {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	return json.NewEncoder(w).Encode(v)
}

// wrap adds the safety checks every request must pass and maps errors to JSON.
func wrap(h handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Cache-Control", "no-store")
		w.Header().Set("X-Content-Type-Options", "nosniff")
		host := r.Host
		if h, _, err := net.SplitHostPort(r.Host); err == nil {
			host = h
		}
		if host != "127.0.0.1" && host != "localhost" && host != "::1" {
			writeJSON(w, http.StatusForbidden, J{"error": "this server only answers on localhost"})
			return
		}
		if origin := r.Header.Get("Origin"); r.Method != http.MethodGet && origin != "" && origin != "http://"+r.Host {
			writeJSON(w, http.StatusForbidden, J{"error": "cross-origin requests are not allowed"})
			return
		}
		r.Body = http.MaxBytesReader(w, r.Body, maxBody)
		if err := h(w, r); err != nil {
			writeJSON(w, statusFor(err), J{"error": errText(err)})
		}
	})
}

func bad(format string, args ...any) error {
	return fmt.Errorf("%w: %s", ErrBad, fmt.Sprintf(format, args...))
}

func readJSON(r *http.Request, into any) error {
	body, err := io.ReadAll(r.Body)
	if err != nil {
		return err
	}
	if len(body) == 0 {
		body = []byte("{}")
	}
	if json.Unmarshal(body, into) != nil {
		return bad("body is not valid JSON")
	}
	return nil
}

func NewServer(sim *Simulation, port, gatewayPort int) *Server {
	return &Server{sim: sim, Port: port, GatewayPort: gatewayPort}
}

func (s *Server) Start() error {
	api := http.NewServeMux()
	route := func(mux *http.ServeMux, pattern string, h handler) { mux.Handle(pattern, wrap(h)) }
	route(api, "GET /{$}", s.index)
	route(api, "GET /api/state", func(w http.ResponseWriter, r *http.Request) error { return writeJSON(w, 200, s.sim.Snapshot()) })
	route(api, "GET /api/log", func(w http.ResponseWriter, r *http.Request) error { return writeJSON(w, 200, s.sim.logSnapshot()) })
	route(api, "GET /api/events", s.events)
	route(api, "GET /api/messages", func(w http.ResponseWriter, r *http.Request) error { return writeJSON(w, 200, s.sim.Messages()) })
	route(api, "POST /api/messages", s.sendMessage)
	route(api, "POST /api/nodes", s.addNode)
	route(api, "GET /api/nodes/{name}", s.nodeDetail)
	route(api, "POST /api/nodes/{name}/{action}", s.nodePower)
	route(api, "POST /api/files", s.putFile)
	route(api, "GET /api/files/{id}/download", s.download)
	route(api, "GET /api/files/{id}/link", s.fileLink)
	route(api, "POST /api/get", s.getByLink)
	route(api, "POST /api/sites", s.publish)
	route(api, "GET /api/resolve", s.resolve)
	route(api, "GET /api/samples", s.samples)
	route(api, "POST /api/bench", s.bench)
	route(api, "POST /api/config", s.config)
	route(api, "GET /site/", s.toGateway)

	gate := http.NewServeMux()
	route(gate, "GET /site/", s.gateway)

	for i, mux := range []*http.ServeMux{api, gate} {
		port := []*int{&s.Port, &s.GatewayPort}[i]
		ln, err := net.Listen("tcp", fmt.Sprintf("127.0.0.1:%d", *port))
		if err != nil {
			return err
		}
		*port = ln.Addr().(*net.TCPAddr).Port // matters when port 0 asked for "any free port"
		srv := &http.Server{Handler: mux, ReadHeaderTimeout: 10 * time.Second}
		s.servers = append(s.servers, srv)
		go srv.Serve(ln)
	}
	s.sim.GatewayPort = s.GatewayPort
	return nil
}

func (s *Server) Stop() {
	for _, srv := range s.servers {
		srv.Close()
	}
}

// ----------------------------------------------------------------- handlers

func (s *Server) index(w http.ResponseWriter, r *http.Request) error {
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	_, err := w.Write(assets.Dashboard)
	return err
}

// events is a server-sent event stream: batched network events ten times a
// second, plus a full state snapshot once a second.
func (s *Server) events(w http.ResponseWriter, r *http.Request) error {
	flusher, ok := w.(http.Flusher)
	if !ok {
		return errors.New("streaming is not supported")
	}
	w.Header().Set("Content-Type", "text/event-stream")
	ch := s.sim.subscribe()
	defer s.sim.unsubscribe(ch)
	ticker := time.NewTicker(100 * time.Millisecond)
	defer ticker.Stop()
	for n := 0; ; n++ {
		events, rpcs := []Event{}, 0
	drain:
		for {
			select {
			case ev := <-ch:
				if ev["t"] == "rpc" {
					rpcs++
					if rpcs > 120 {
						continue // drawing more than this per frame is just noise
					}
				}
				events = append(events, ev)
			default:
				break drain
			}
		}
		msg := J{"events": events, "rpcs": rpcs}
		if n%10 == 0 {
			msg["state"] = s.sim.Snapshot()
		}
		data, _ := json.Marshal(msg)
		if _, err := fmt.Fprintf(w, "data: %s\n\n", data); err != nil {
			return nil
		}
		flusher.Flush()
		select {
		case <-r.Context().Done(): // the browser went away
			return nil
		case <-ticker.C:
		}
	}
}

func (s *Server) sendMessage(w http.ResponseWriter, r *http.Request) error {
	var p struct{ From, To, Text string }
	if err := readJSON(r, &p); err != nil {
		return err
	}
	text := strings.TrimSpace(p.Text)
	if text == "" || len(text) > 2000 {
		return bad("message text must be 1-2000 characters")
	}
	rec, err := s.sim.Send(p.From, p.To, text)
	if err != nil {
		return err
	}
	return writeJSON(w, 200, rec)
}

func (s *Server) addNode(w http.ResponseWriter, r *http.Request) error {
	var p struct{ Kind string }
	if err := readJSON(r, &p); err != nil {
		return err
	}
	if len(s.sim.allNodes()) >= 80 {
		return bad("the simulation is capped at 80 nodes")
	}
	n, err := s.sim.AddNode(p.Kind)
	if err != nil {
		return err
	}
	return writeJSON(w, 200, J{"name": n.Name})
}

func (s *Server) nodeDetail(w http.ResponseWriter, r *http.Request) error {
	n, err := s.sim.node(r.PathValue("name"))
	if err != nil {
		return err
	}
	n.mu.Lock()
	defer n.mu.Unlock()
	peers := []string{}
	for _, c := range n.table.all() {
		peers = append(peers, c.Name)
	}
	sort.Strings(peers)
	return writeJSON(w, 200, J{
		"name": n.Name, "kind": n.Kind, "id": n.ID.String(), "online": n.online.Load(), "peers": peers,
		"blocks": len(n.blocks), "bytes": n.storedBytes(),
		"inbox": n.inbox[max(0, len(n.inbox)-50):], "sent": n.sent[max(0, len(n.sent)-50):],
	})
}

func (s *Server) nodePower(w http.ResponseWriter, r *http.Request) error {
	name := r.PathValue("name")
	var err error
	switch r.PathValue("action") {
	case "kill":
		err = s.sim.Kill(name)
	case "revive":
		err = s.sim.Revive(name)
	default:
		err = fmt.Errorf("%w: unknown action", ErrNotFound)
	}
	if err != nil {
		return err
	}
	n, _ := s.sim.node(name)
	return writeJSON(w, 200, J{"name": name, "online": n.online.Load()})
}

func (s *Server) putFile(w http.ResponseWriter, r *http.Request) error {
	data, err := io.ReadAll(r.Body)
	if err != nil {
		return err
	}
	name := strings.TrimSpace(r.URL.Query().Get("name"))
	if name == "" {
		name = "untitled"
	}
	if len(name) > 200 {
		name = name[:200]
	}
	e, err := s.sim.PutFile(name, data, r.URL.Query().Get("via"))
	if err != nil {
		return err
	}
	return writeJSON(w, 200, J{"id": e.ID, "link": e.Link, "name": e.Name, "size": e.Size, "stored": e.Stored, "via": e.Via, "chunks": len(e.Blocks) - 1})
}

var unsafeName = regexp.MustCompile(`[^A-Za-z0-9._-]`)

func sendFile(w http.ResponseWriter, name string, data []byte) error {
	leaf := path.Base(name)
	safe := unsafeName.ReplaceAllString(leaf, "_")
	w.Header().Set("Content-Type", "application/octet-stream")
	w.Header().Set("Content-Disposition", fmt.Sprintf(`attachment; filename="%s"; filename*=UTF-8''%s`, safe, url.PathEscape(leaf)))
	w.Header().Set("X-Piper-Name", url.PathEscape(name))
	_, err := w.Write(data)
	return err
}

func (s *Server) fileByID(r *http.Request) (FileEntry, error) {
	id, err := strconv.Atoi(r.PathValue("id"))
	if err != nil {
		return FileEntry{}, fmt.Errorf("%w: no such file", ErrNotFound)
	}
	return s.sim.File(id)
}

func (s *Server) download(w http.ResponseWriter, r *http.Request) error {
	e, err := s.fileByID(r)
	if err != nil {
		return err
	}
	m, data, err := s.sim.GetFile(e.Link, r.URL.Query().Get("via"))
	if err != nil {
		return err
	}
	return sendFile(w, m.Name, data)
}

func (s *Server) fileLink(w http.ResponseWriter, r *http.Request) error {
	e, err := s.fileByID(r)
	if err != nil {
		return err
	}
	return writeJSON(w, 200, J{"link": e.Link})
}

func (s *Server) getByLink(w http.ResponseWriter, r *http.Request) error {
	var p struct{ Link, Via string }
	if err := readJSON(r, &p); err != nil {
		return err
	}
	m, data, err := s.sim.GetFile(p.Link, p.Via)
	if err != nil {
		return err
	}
	return sendFile(w, m.Name, data)
}

func (s *Server) publish(w http.ResponseWriter, r *http.Request) error {
	var p struct{ Files map[string]string }
	if err := readJSON(r, &p); err != nil {
		return err
	}
	if p.Files == nil {
		return bad("expected {'files': {path: base64}}")
	}
	content := map[string][]byte{}
	for name, b64 := range p.Files {
		data, err := base64.StdEncoding.DecodeString(b64)
		if err != nil {
			return bad("file contents must be base64")
		}
		content[name] = data
	}
	e, err := s.sim.Publish(r.URL.Query().Get("name"), content, r.URL.Query().Get("via"))
	if err != nil {
		return err
	}
	return writeJSON(w, 200, J{"name": e.Name, "link": e.Link, "files": e.Files, "size": e.Size, "stored": e.Stored, "via": e.Via})
}

func (s *Server) resolve(w http.ResponseWriter, r *http.Request) error {
	node, err := s.sim.pick(r.URL.Query().Get("via"))
	if err != nil {
		return err
	}
	name := r.URL.Query().Get("name")
	link, err := resolveSite(node, name)
	if err != nil {
		return err
	}
	return writeJSON(w, 200, J{"name": name, "link": link})
}

func (s *Server) samples(w http.ResponseWriter, r *http.Request) error {
	out := []J{}
	for _, sm := range samples {
		out = append(out, J{"id": sm.id, "label": sm.label})
	}
	return writeJSON(w, 200, out)
}

func (s *Server) bench(w http.ResponseWriter, r *http.Request) error {
	body, err := io.ReadAll(r.Body)
	if err != nil {
		return err
	}
	data, label, truncated := body, r.URL.Query().Get("name"), false
	if id := r.URL.Query().Get("sample"); id != "" {
		var ok bool
		if data, label, ok = sample(id, 64*1024); !ok {
			return fmt.Errorf("%w: no sample named '%s'", ErrNotFound, id)
		}
	} else if len(data) > benchLimit {
		data, truncated = data[:benchLimit], true
	}
	if len(data) == 0 {
		return bad("nothing to benchmark")
	}
	if label == "" {
		label = "upload"
	}
	return writeJSON(w, 200, J{"label": label, "size": len(data), "truncated": truncated, "rows": runBench(data)})
}

func (s *Server) config(w http.ResponseWriter, r *http.Request) error {
	var p struct {
		Latency []int    `json:"latency_ms"`
		Loss    *float64 `json:"loss"`
	}
	if err := readJSON(r, &p); err != nil {
		return err
	}
	lo, hi, loss := s.sim.net.conditions()
	if p.Latency != nil {
		if len(p.Latency) != 2 || p.Latency[0] < 0 || p.Latency[0] > p.Latency[1] || p.Latency[1] > 2000 {
			return bad("latency must satisfy 0 <= low <= high <= 2000")
		}
		lo, hi = p.Latency[0], p.Latency[1]
	}
	if p.Loss != nil {
		if *p.Loss < 0 || *p.Loss > 0.5 {
			return bad("loss must be between 0 and 0.5")
		}
		loss = *p.Loss
	}
	s.sim.net.setConditions(lo, hi, loss)
	return writeJSON(w, 200, J{"latency_ms": []int{lo, hi}, "loss": loss})
}

var sitePath = regexp.MustCompile(`^/site/([a-z0-9-]+)(/.*)?$`)

// toGateway: sites are not served from the API's origin; send the browser to the gateway port.
func (s *Server) toGateway(w http.ResponseWriter, r *http.Request) error {
	m := sitePath.FindStringSubmatch(r.URL.Path)
	if m == nil {
		return fmt.Errorf("%w: no such page", ErrNotFound)
	}
	host, _, _ := net.SplitHostPort(r.Host)
	rest := m[2]
	if rest == "" {
		rest = "/"
	}
	http.Redirect(w, r, fmt.Sprintf("http://%s:%d/site/%s%s", host, s.GatewayPort, m[1], rest), http.StatusFound)
	return nil
}

var mimeTypes = map[string]string{
	".html": "text/html; charset=utf-8", ".css": "text/css; charset=utf-8", ".js": "application/javascript; charset=utf-8",
	".json": "application/json; charset=utf-8", ".txt": "text/plain; charset=utf-8", ".svg": "image/svg+xml",
	".png": "image/png", ".jpg": "image/jpeg", ".gif": "image/gif", ".ico": "image/x-icon", ".woff2": "font/woff2",
}

func (s *Server) gateway(w http.ResponseWriter, r *http.Request) error {
	m := sitePath.FindStringSubmatch(r.URL.Path)
	if m == nil {
		return fmt.Errorf("%w: no such page", ErrNotFound)
	}
	if m[2] == "" {
		http.Redirect(w, r, "/site/"+m[1]+"/", http.StatusFound)
		return nil
	}
	data, err := s.sim.SiteFile(m[1], m[2], r.URL.Query().Get("via"))
	if err != nil {
		return err
	}
	ext := path.Ext(strings.TrimRight(m[2], "/"))
	ctype := "text/html; charset=utf-8" // directories serve their index.html
	if ext != "" {
		if ctype = mimeTypes[ext]; ctype == "" {
			if ctype = mime.TypeByExtension(ext); ctype == "" {
				ctype = "application/octet-stream"
			}
		}
	}
	w.Header().Set("Content-Type", ctype)
	_, err = w.Write(data)
	return err
}
