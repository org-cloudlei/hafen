package main

import (
	"io"
	"log"
	"net"
	"net/http/httputil"
	"os"
	"os/exec"
)

// On the Mac, the runner container reaches moby-proxy through host.docker.internal.
// On OrbStack a client that half-closes its TCP connection (docker run with no
// stdin) can get a reset while it is still reading the response. This also happens
// with plain TCP, without Docker's protocol or an engine (#55).
//
// Leave the write half of that one hop open. The runner sends the request stream
// in chunks, with a final zero chunk for EOF. The Mac turns EOF back into a real
// half-close on a loopback connection to the ordinary proxy. The response travels
// unchanged. Neither end needs to parse Docker traffic.
type bridgeSide int

const (
	runnerSide bridgeSide = iota
	hostSide
)

func bridge(target string, side bridgeSide) (net.Listener, error) {
	ln, err := net.ListenTCP("tcp4", &net.TCPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		return nil, err
	}
	go func() {
		for {
			client, err := ln.AcceptTCP()
			if err != nil {
				return
			}
			go forward(client, target, side)
		}
	}()
	return ln, nil
}

func forward(client *net.TCPConn, target string, side bridgeSide) {
	defer client.Close()
	back, err := net.Dial("tcp", target)
	if err != nil {
		log.Printf("moby-proxy: bridge dial: %v", err)
		return
	}
	defer back.Close()

	done := make(chan struct{})
	go func() {
		defer close(done)
		if side == runnerSide {
			out := httputil.NewChunkedWriter(back)
			if _, err := io.Copy(out, client); err == nil && out.Close() == nil {
				return
			}
		} else {
			if _, err := io.Copy(back, httputil.NewChunkedReader(client)); err == nil {
				back.(*net.TCPConn).CloseWrite()
				return
			}
		}
		back.Close()
	}()
	if _, err := io.Copy(client, back); err != nil {
		return
	}
	client.CloseWrite()
	<-done
}

// Run exactly one Linux test binary with a private loopback endpoint. Keep its
// output and exit status, including a failed test or a crash, visible to xtask.
func runBridged(target string, args []string) int {
	ln, err := bridge(target, runnerSide)
	if err != nil {
		log.Fatal(err)
	}
	defer ln.Close()
	cmd := exec.Command(args[0], args[1:]...)
	cmd.Env = append(os.Environ(), "DOCKER_HOST=tcp://"+ln.Addr().String())
	cmd.Stdin, cmd.Stdout, cmd.Stderr = os.Stdin, os.Stdout, os.Stderr
	if err := cmd.Run(); err != nil {
		if exit, ok := err.(*exec.ExitError); ok && exit.ExitCode() >= 0 {
			return exit.ExitCode()
		}
		log.Printf("moby-proxy: runner: %v", err)
		return 1
	}
	return 0
}
