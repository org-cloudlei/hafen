#!/usr/bin/env python3
"""Measure a published TCP sink and source on the guest IP. See network.md for setup."""

import argparse
import socket
import statistics
import time


def measure(host, port, upload, buffer, seconds):
    with socket.create_connection((host, port), timeout=5) as stream:
        transferred = 0
        start = time.monotonic()
        while time.monotonic() - start < seconds:
            if upload:
                stream.sendall(buffer)
                transferred += len(buffer)
            else:
                size = stream.recv_into(buffer)
                if not size:
                    raise EOFError("source closed during download")
                transferred += size
        if upload:
            # Wait for the sink to drain the last write and close its connection.
            stream.shutdown(socket.SHUT_WR)
            if stream.recv(1):
                raise ValueError("unexpected data from sink")
        return transferred * 8e-9 / (time.monotonic() - start)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", help="guest IPv4 address")
    parser.add_argument("--sink", type=int, default=15001)
    parser.add_argument("--source", type=int, default=15002)
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--seconds", type=int, default=2)
    args = parser.parse_args()
    if args.samples < 1 or args.seconds < 1:
        parser.error("samples and seconds must be positive")

    buffer = bytearray(1 << 20)
    uploads, downloads = [], []
    print("sample   upload   download  (Gbit/s)")
    for i in range(args.samples + 1):
        up = measure(args.host, args.sink, True, buffer, args.seconds)
        down = measure(args.host, args.source, False, buffer, args.seconds)
        print(f"{i or 'warmup':>6} {up:8.2f} {down:10.2f}", flush=True)
        if i:
            uploads.append(up)
            downloads.append(down)
    print(f"median {statistics.median(uploads):8.2f} {statistics.median(downloads):10.2f}")


if __name__ == "__main__":
    main()
