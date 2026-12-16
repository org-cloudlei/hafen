package main

import (
	"bufio"
	"context"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func TestStubKeyStripsAPIVersion(t *testing.T) {
	for path, want := range map[string]string{
		"/v1.51/networks":        "GET /networks",
		"/networks":              "GET /networks",
		"/v1.44/volumes?x=1":     "GET /volumes",
		"/v1.51/networks/bridge": "GET /networks/bridge",
	} {
		if got := stubKey(httptest.NewRequest("GET", path, nil)); got != want {
			t.Errorf("stubKey(%q) = %q, want %q", path, got, want)
		}
	}
}

func TestOnlyUnknownRoutesAreStubbed(t *testing.T) {
	cases := []struct {
		status int
		body   string
		want   bool
	}{
		{404, `{"message":"page not found"}`, true},
		{404, `{"message":"No such network: x"}`, false},
		{404, `not json`, false},
		{200, `{"message":"page not found"}`, false},
		{501, `{"message":"page not found"}`, false},
	}
	for _, c := range cases {
		if got := isRouteNotFound(c.status, []byte(c.body)); got != c.want {
			t.Errorf("isRouteNotFound(%d, %s) = %v, want %v", c.status, c.body, got, c.want)
		}
	}
}

// An attach client that closes stdin must still get the output, as with the engine directly.
func TestTunnelKeepsOutputAfterStdinCloses(t *testing.T) {
	t.Run("direct", func(t *testing.T) { checkTunnel(t, false) })
	t.Run("Mac runner", func(t *testing.T) { checkTunnel(t, true) })
}

func checkTunnel(t *testing.T, bridged bool) {
	engine, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer engine.Close()
	go func() {
		conn, err := engine.Accept()
		if err != nil {
			return
		}
		defer conn.Close()
		r := bufio.NewReader(conn)
		req, err := http.ReadRequest(r)
		if err != nil {
			return
		}
		body, _ := io.ReadAll(req.Body)
		io.WriteString(conn, "HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n")
		stdin, _ := io.ReadAll(r) // until the client's half-close
		fmt.Fprintf(conn, "body=%s stdin=%s output-after-eof", body, stdin)
	}()
	dial := func(ctx context.Context, _, _ string) (net.Conn, error) {
		var d net.Dialer
		return d.DialContext(ctx, "tcp", engine.Addr().String())
	}
	proxy := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		tunnel(w, r, dial)
	}))
	defer proxy.Close()

	addr := strings.TrimPrefix(proxy.URL, "http://")
	if bridged {
		addr = testBridge(t, testBridge(t, addr, hostSide), runnerSide)
	}
	conn, err := net.Dial("tcp", addr)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	io.WriteString(conn, "POST /exec/x/start HTTP/1.1\r\nHost: docker\r\nConnection: Upgrade\r\n"+
		"Upgrade: tcp\r\nContent-Length: 2\r\n\r\n{}stdin-data")
	conn.(*net.TCPConn).CloseWrite()
	conn.SetReadDeadline(time.Now().Add(5 * time.Second))
	got, err := io.ReadAll(conn)
	if err != nil {
		t.Fatal(err)
	}
	want := "body={} stdin=stdin-data output-after-eof"
	if !strings.HasSuffix(string(got), want) {
		t.Fatalf("got %q, want suffix %q", got, want)
	}
}
