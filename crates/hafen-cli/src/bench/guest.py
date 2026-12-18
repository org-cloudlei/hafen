"""Container side of the `hafen bench` read and TCP scenarios (bench/methodology.md).

Runs with `python3 -I -c <this file> <command> ...` in the pinned Python image, so every engine
executes the same interpreter from the same layers. Standard library only. Each command prints
one line of JSON on stdout; errors exit non-zero with a message on stderr.

  verify PATH                  size, permission bits and SHA-256 of PATH (untimed check)
  read PATH SIZE cold|warm     time one sequential read of PATH in 1 MiB reads
  serve PORT                   TCP sink/source on PORT, one connection at a time

`read`: the timer runs from before `open` to after `close`. `cold` first drops the file's pages
from the guest page cache (posix_fadvise DONTNEED, untimed); `warm` first reads the file once
(untimed), so the timed pass finds it in the guest page cache.

`serve` protocol (big-endian): the client sends one byte command and a u64 count.
  b"U" n   the client sends n bytes; the server replies with the u64 count it received
  b"D" n   the server sends n bytes
  b"P" 0   the server replies b"P" (readiness check)
"""

import hashlib
import json
import os
import socket
import struct
import sys
import time

CHUNK = 1 << 20


def verify(path):
    st = os.stat(path)
    digest = hashlib.sha256()
    buf = bytearray(CHUNK)
    view = memoryview(buf)
    with open(path, "rb", buffering=0) as f:
        while True:
            n = f.readinto(buf)
            if not n:
                break
            digest.update(view[:n])
    return {"size": st.st_size, "mode": st.st_mode & 0o7777, "sha256": digest.hexdigest()}


def read_once(path, buf):
    total = 0
    with open(path, "rb", buffering=0) as f:
        while True:
            n = f.readinto(buf)
            if not n:
                return total
            total += n


def read(path, size, mode):
    buf = bytearray(CHUNK)
    evicted = False
    if mode == "cold":
        fd = os.open(path, os.O_RDONLY)
        try:
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
            evicted = True
        finally:
            os.close(fd)
    elif mode == "warm":
        read_once(path, buf)
    else:
        raise ValueError(f"unknown read mode {mode!r}")
    start = time.perf_counter_ns()
    total = read_once(path, buf)
    ns = time.perf_counter_ns() - start
    if total != size:
        raise ValueError(f"read {total} bytes, expected {size}")
    return {"ns": ns, "bytes": total, "mode": mode, "evicted": evicted}


def recv_exact(conn, n):
    data = bytearray()
    while len(data) < n:
        part = conn.recv(n - len(data))
        if not part:
            raise EOFError("connection closed early")
        data += part
    return bytes(data)


def handle(conn, source, sink):
    cmd, n = struct.unpack(">cQ", recv_exact(conn, 9))
    if cmd == b"P":
        conn.sendall(b"P")
    elif cmd == b"U":
        view = memoryview(sink)
        got = 0
        while got < n:
            k = conn.recv_into(view, min(CHUNK, n - got))
            if not k:
                break
            got += k
        conn.sendall(struct.pack(">Q", got))
    elif cmd == b"D":
        view = memoryview(source)
        left = n
        while left:
            k = min(CHUNK, left)
            conn.sendall(view[:k])
            left -= k
    else:
        raise ValueError(f"unknown command {cmd!r}")


def serve(port):
    source = bytes(CHUNK)
    sink = bytearray(CHUNK)
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as srv:
        srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        # Port zero is used only by the fake engine running on the host.
        srv.bind(("127.0.0.1" if port == 0 else "0.0.0.0", port))
        srv.listen(8)
        print(json.dumps({"listening": srv.getsockname()[1]}), flush=True)
        while True:
            conn, _ = srv.accept()
            with conn:
                try:
                    handle(conn, source, sink)
                except (OSError, EOFError, ValueError, struct.error) as e:
                    print(f"connection failed: {e}", file=sys.stderr, flush=True)


def main(argv):
    if len(argv) == 2 and argv[0] == "verify":
        print(json.dumps(verify(argv[1])))
    elif len(argv) == 4 and argv[0] == "read":
        print(json.dumps(read(argv[1], int(argv[2]), argv[3])))
    elif len(argv) == 2 and argv[0] == "serve":
        serve(int(argv[1]))
    else:
        print(__doc__, file=sys.stderr)
        sys.exit(2)


if __name__ == "__main__":
    main(sys.argv[1:])
