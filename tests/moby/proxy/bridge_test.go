package main

import (
	"bytes"
	"errors"
	"io"
	"net"
	"net/http/httputil"
	"os"
	"testing"
	"time"
)

func testBridge(t *testing.T, target string, side bridgeSide) string {
	t.Helper()
	ln, err := bridge(target, side)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	return ln.Addr().String()
}

// An ordinary loopback TCP connection preserves queued output on half-close.
// Check the property needed on the Mac hop directly: the runner signals EOF
// in the byte stream and leaves the socket open for a slow response.
func TestRunnerKeepsWriteHalfOpenUntilOutputEnds(t *testing.T) {
	listener, err := net.ListenTCP("tcp4", &net.TCPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	deadline := time.Now().Add(10 * time.Second)
	listener.SetDeadline(deadline)
	addr := testBridge(t, listener.Addr().String(), runnerSide)
	client, err := net.Dial("tcp", addr)
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	client.SetDeadline(deadline)
	host, err := listener.Accept()
	if err != nil {
		t.Fatal(err)
	}
	defer host.Close()
	host.SetDeadline(deadline)
	input := bytes.Repeat([]byte("stdin\x00\r\n0\r\n"), 8192)
	if _, err := client.Write(input); err != nil {
		t.Fatal(err)
	}
	if err := client.(*net.TCPConn).CloseWrite(); err != nil {
		t.Fatal(err)
	}
	got, err := io.ReadAll(httputil.NewChunkedReader(host))
	if err != nil || !bytes.Equal(got, input) {
		t.Fatalf("stdin: got %d bytes, want %d, err %v", len(got), len(input), err)
	}
	host.SetReadDeadline(time.Now().Add(100 * time.Millisecond))
	if _, err := host.Read(make([]byte, 1)); !errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("expected the TCP write half to stay open, got %v", err)
	}

	want := bytes.Repeat([]byte("^@"), 2_048_000)
	wrote := make(chan error, 1)
	go func() {
		_, err := host.Write(want)
		host.Close()
		wrote <- err
	}()
	got, err = io.ReadAll(client)
	if err != nil || !bytes.Equal(got, want) {
		t.Fatalf("stdout: got %d bytes, want %d, err %v", len(got), len(want), err)
	}
	if err := <-wrote; err != nil {
		t.Fatal(err)
	}
}

func TestRunnerPreservesTestExitCode(t *testing.T) {
	code := runBridged("127.0.0.1:0", []string{"sh", "-c", `case "$DOCKER_HOST" in tcp://127.0.0.1:*) exit 7;; *) exit 1;; esac`})
	if code != 7 {
		t.Fatalf("got exit code %d, want 7", code)
	}
}
