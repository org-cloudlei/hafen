// Command moby-proxy forwards the Docker Engine API from a loopback TCP port to the engine under
// test, for the Moby integration suite run by `cargo xtask moby`.
//
// Moby's test binaries only build for Linux, so on a Mac they run in a container of another Linux
// engine and cannot reach a Unix socket on the host; they reach this proxy over TCP instead.
//
// The proxy also answers the few list endpoints that the suite's setup (ProtectAll, Clean) calls
// before every test, but only while the engine does not implement them: if the engine answers a
// stubbable request with Docker's "page not found" 404 (an unknown route, not a missing object),
// the proxy replies with an empty list and records the endpoint in the stub log, so the results
// say which endpoints were stubbed. Every other request passes through unchanged. Hijacked
// attach/exec streams (Upgrade: tcp) are tunnelled byte for byte, half-closes included: a client
// that closes stdin still receives the output, as with the engine directly (httputil.ReverseProxy
// would close both directions).
//
// Usage: moby-proxy -upstream unix:///path/docker.sock|tcp://host:port -listen 127.0.0.1:0
// -stub-log FILE [-no-stub]. The first line on stdout is the address it listens on.
package main

import (
	"bytes"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"regexp"
	"strings"
	"sync"
)

// stubs maps "METHOD /path" (without the API version prefix) to the body served while the
// engine answers the route with "page not found".
var stubs = map[string]string{
	"GET /networks": `[]`,
	"GET /volumes":  `{"Volumes":[],"Warnings":null}`,
	"GET /plugins":  `[]`,
}

var versionPrefix = regexp.MustCompile(`^/v[0-9]+(\.[0-9]+)*`)

// stubKey returns the stub table key of a request.
func stubKey(r *http.Request) string {
	return r.Method + " " + versionPrefix.ReplaceAllString(r.URL.Path, "")
}

// isRouteNotFound reports whether a response is the engine's answer to an unknown route.
func isRouteNotFound(status int, body []byte) bool {
	if status != http.StatusNotFound {
		return false
	}
	var msg struct {
		Message string `json:"message"`
	}
	return json.Unmarshal(body, &msg) == nil && msg.Message == "page not found"
}

type closeWriter interface {
	CloseWrite() error
}

// tunnel forwards an upgrade request (attach, exec start) to the engine and then copies bytes in
// both directions; when one side stops sending, the other side's write half is closed.
func tunnel(w http.ResponseWriter, r *http.Request, dial func(context.Context, string, string) (net.Conn, error)) {
	back, err := dial(r.Context(), "", "")
	if err != nil {
		http.Error(w, err.Error(), http.StatusBadGateway)
		return
	}
	defer back.Close()
	// The request body (exec start options) must be read before the hijack.
	body, err := io.ReadAll(io.LimitReader(r.Body, 1<<20))
	if err != nil {
		http.Error(w, err.Error(), http.StatusBadRequest)
		return
	}
	r.Body = io.NopCloser(bytes.NewReader(body))
	r.ContentLength = int64(len(body))
	client, buffered, err := http.NewResponseController(w).Hijack()
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	defer client.Close()
	if err := r.Write(back); err != nil {
		return
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		// buffered.Reader holds what the client sent after the request head (e.g. stdin).
		io.Copy(back, buffered.Reader)
		if cw, ok := back.(closeWriter); ok {
			cw.CloseWrite()
		}
	}()
	io.Copy(client, back)
	if cw, ok := client.(closeWriter); ok {
		cw.CloseWrite()
	}
	<-done
}

type stubLog struct {
	mu   sync.Mutex
	path string
	seen map[string]bool
}

func (l *stubLog) record(key string) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.seen[key] {
		return
	}
	l.seen[key] = true
	f, err := os.OpenFile(l.path, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		log.Printf("moby-proxy: cannot write stub log: %v", err)
		return
	}
	defer f.Close()
	fmt.Fprintln(f, key)
}

func dialer(upstream string) (func(ctx context.Context, _, _ string) (net.Conn, error), error) {
	u, err := url.Parse(upstream)
	if err != nil {
		return nil, err
	}
	var d net.Dialer
	switch u.Scheme {
	case "unix":
		return func(ctx context.Context, _, _ string) (net.Conn, error) {
			return d.DialContext(ctx, "unix", u.Path)
		}, nil
	case "tcp", "http":
		return func(ctx context.Context, _, _ string) (net.Conn, error) {
			return d.DialContext(ctx, "tcp", u.Host)
		}, nil
	default:
		return nil, fmt.Errorf("unsupported upstream %q (unix:// or tcp://)", upstream)
	}
}

func main() {
	upstream := flag.String("upstream", "", "engine address: unix:///path or tcp://host:port")
	listen := flag.String("listen", "127.0.0.1:0", "TCP address to listen on")
	logPath := flag.String("stub-log", "", "file that records the stubbed endpoints")
	noStub := flag.Bool("no-stub", false, "never stub, pass every 404 through")
	fromRunner := flag.Bool("from-runner", false, "accept the Mac runner bridge on loopback")
	toHost := flag.String("to-host", "", "bridge to host:port and run the test command after --")
	flag.Parse()
	if *toHost != "" {
		if flag.NArg() == 0 {
			log.Fatal("moby-proxy: -to-host needs a command")
		}
		os.Exit(runBridged(*toHost, flag.Args()))
	}

	dial, err := dialer(*upstream)
	if err != nil {
		log.Fatalf("moby-proxy: %v", err)
	}
	transport := &http.Transport{DialContext: dial, DisableCompression: true}
	proxy := &httputil.ReverseProxy{
		Rewrite: func(r *httputil.ProxyRequest) {
			r.Out.URL.Scheme = "http"
			r.Out.URL.Host = "docker"
			r.Out.Host = r.In.Host
		},
		Transport:     transport,
		FlushInterval: -1, // stream logs, events and pull progress immediately
	}
	stubbed := &stubLog{path: *logPath, seen: map[string]bool{}}

	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Upgrade") != "" {
			tunnel(w, r, dial)
			return
		}
		body, ok := stubs[stubKey(r)]
		if *noStub || !ok {
			proxy.ServeHTTP(w, r)
			return
		}
		// Small list requests: ask the engine first, stub only an unknown route.
		out := r.Clone(r.Context())
		out.RequestURI = ""
		out.URL.Scheme = "http"
		out.URL.Host = "docker"
		resp, err := transport.RoundTrip(out)
		if err != nil {
			http.Error(w, err.Error(), http.StatusBadGateway)
			return
		}
		defer resp.Body.Close()
		data, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
		if err != nil {
			http.Error(w, err.Error(), http.StatusBadGateway)
			return
		}
		if isRouteNotFound(resp.StatusCode, data) {
			if *logPath != "" {
				stubbed.record(strings.TrimSpace(stubKey(r)))
			}
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusOK)
			io.WriteString(w, body)
			return
		}
		for k, vs := range resp.Header {
			for _, v := range vs {
				w.Header().Add(k, v)
			}
		}
		w.WriteHeader(resp.StatusCode)
		io.Copy(w, bytes.NewReader(data))
	})

	ln, err := net.Listen("tcp", *listen)
	if err != nil {
		log.Fatalf("moby-proxy: %v", err)
	}
	addr := ln.Addr().String()
	if *fromRunner {
		entry, err := bridge(addr, hostSide)
		if err != nil {
			log.Fatal(err)
		}
		defer entry.Close()
		addr = entry.Addr().String()
	}
	fmt.Println(addr)
	os.Stdout.Sync()
	log.Fatal(http.Serve(ln, handler))
}
