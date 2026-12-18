#!/usr/bin/env python3
"""A fake Docker Engine API for checking `hafen bench` itself (bench/methodology.md).

Serves the calls `hafen bench` makes on a Unix socket. Containers whose command starts with
`python3` (the read and TCP scenarios) run as host processes, with `/data` mapped to the bind
mount's source and the TCP server on a free port; every other container exits 0 at once. Images
report the pinned linux/arm64 layers. No VM, no isolation: the numbers it yields are the ceiling
of the instrument (Python helper, host client, loopback) on this machine, never an engine result.

    work=$(mktemp -d /tmp/hafen-fake.XXXXXX)
    python3 -I bench/fake-engine.py "$work/api.sock" &
    target/debug/hafen bench -e "fake=unix://$work/api.sock" --baseline fake \\
        -s read-warm,tcp-upload,tcp-download -n 10

`read-cold` needs Linux (`posix_fadvise`); on a tmpfs the page cache cannot be dropped at all.
"""

import json
import os
import socketserver
import struct
import subprocess
import sys
import threading
import urllib.parse
from http.server import BaseHTTPRequestHandler
from pathlib import Path

ALPINE = ["sha256:4154419d13c4db5f2e910214abf684812a6cc507f3e8d77e793da4ce07adedfd"]
PYTHON = [
    "sha256:dffde27e47b1a49c13d02cea2eb7f917ba25136c4d2f25dd4c09c0f74e182322",
    "sha256:29f61ae2f57d1aa46a21a1945ed02fccca17ce6eb5664b5df9bc9a2e2fe46a7c",
    "sha256:d73f7307f9ce665d21c2fc24e4f8613276e91f4f9e705bbfe2592b2d2f56b7a4",
    "sha256:1cbd933318ec706c018afc4c1c63bd93342b266ba470267ef2728316e9f24d2c",
]
NODE = [
    "sha256:dffde27e47b1a49c13d02cea2eb7f917ba25136c4d2f25dd4c09c0f74e182322",
    "sha256:1095c22a4bd41dd0978fc1a7ddcc3a564b9503f9eb4a2dbfc3928ccee144a6b6",
    "sha256:d31c93e01b9d8ace153639826d52e89fd8bfdaa9c313e1825b84b895afaa942c",
    "sha256:fb236837fcdbe4eb551331e0df97c9f05014529e125fa66c18ec00dca0d17e91",
]

LOCK = threading.Lock()
CONTAINERS = {}
VOLUMES = {}
IMAGES = set()
COUNTER = [0]
HELPER = (Path(__file__).resolve().parents[1] / "crates/hafen-cli/src/bench/guest.py").read_text()


def layers(ref):
    if "python" in ref:
        return PYTHON
    if "node" in ref:
        return NODE
    return ALPINE


def start(c):
    cmd = c["body"]["Cmd"]
    if cmd[0] != "python3":
        c["exit"] = 0
        return
    if cmd[:4] != ["python3", "-I", "-c", HELPER]:
        c["exit"] = 1
        c["err"] = b"only the checked-in benchmark helper can run on the host"
        return
    binds = (c["body"].get("HostConfig") or {}).get("Binds") or []
    data = binds[0].split(":")[0] if binds else None
    serve = len(cmd) > 4 and cmd[4] == "serve"
    args = []
    for a in cmd[1:]:
        if data and a.startswith("/data/"):
            a = data + a[len("/data"):]
        elif serve and a == "5201":
            a = "0"
        args.append(a)
    proc = subprocess.Popen([sys.executable, *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    c["proc"] = proc
    if serve:
        c["port"] = json.loads(proc.stdout.readline())["listening"]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def address_string(self):
        return "fake"

    def reply(self, code, body=b"", ctype="application/json"):
        if not isinstance(body, bytes):
            body = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def json_body(self):
        n = int(self.headers.get("Content-Length") or 0)
        return json.loads(self.rfile.read(n)) if n else None

    def container(self, path):
        parts = path.split("/")
        return parts[2], (parts[3] if len(parts) > 3 else ""), CONTAINERS.get(parts[2])

    def do_GET(self):
        url = urllib.parse.urlparse(self.path)
        p = url.path
        if p == "/_ping":
            return self.reply(200, b"OK", "text/plain")
        if p == "/version":
            return self.reply(200, {"Version": "fake", "ApiVersion": "1.47", "Os": "linux",
                                    "Arch": "arm64"})
        if p == "/info":
            return self.reply(200, {"NCPU": os.cpu_count(), "MemTotal": 0,
                                    "OperatingSystem": "fake-engine.py (host processes)"})
        if p == "/images/json":
            return self.reply(200, [])
        if p.startswith("/images/") and p.endswith("/json"):
            ref = urllib.parse.unquote(p[len("/images/"):-len("/json")])
            if ref not in IMAGES:
                return self.reply(404, {"message": "No such image"})
            return self.reply(200, {"Id": "sha256:fake", "Os": "linux", "Architecture": "arm64",
                                    "RootFS": {"Type": "layers", "Layers": layers(ref)}})
        if p == "/containers/json":
            return self.reply(200, [{"Id": i, "Labels": c["body"].get("Labels") or {}}
                                    for i, c in CONTAINERS.items()])
        if p.startswith("/volumes/"):
            volume = VOLUMES.get(p.split("/")[-1])
            if volume is not None:
                return self.reply(200, volume)
            return self.reply(404, {"message": "no such volume"})
        _, action, c = self.container(p)
        if c is None:
            return self.reply(404, {"message": "No such container"})
        if action == "logs":
            out = b""
            for stream, data in ((1, c.get("out", b"")), (2, c.get("err", b""))):
                if data:
                    out += bytes([stream, 0, 0, 0]) + struct.pack(">I", len(data)) + data
            return self.reply(200, out, "application/vnd.docker.multiplexed-stream")
        if action == "json":
            port = c.get("port")
            ports = [{"HostIp": "127.0.0.1", "HostPort": str(port)}] if port else None
            return self.reply(200, {"NetworkSettings": {"Ports": {"5201/tcp": ports}}})
        return self.reply(404, {"message": "not faked"})

    def do_POST(self):
        url = urllib.parse.urlparse(self.path)
        p = url.path
        body = self.json_body()
        if p == "/images/create":
            IMAGES.add(urllib.parse.parse_qs(url.query)["fromImage"][0])
            return self.reply(200, b'{"status":"pulled"}\n')
        if p == "/containers/create":
            with LOCK:
                COUNTER[0] += 1
                cid = f"c{COUNTER[0]}"
                CONTAINERS[cid] = {"body": body}
            return self.reply(201, {"Id": cid})
        if p == "/volumes/create":
            return self.reply(201, VOLUMES.setdefault(body["Name"], body))
        _, action, c = self.container(p)
        if c is None:
            return self.reply(404, {"message": "No such container"})
        if action == "start":
            start(c)
            return self.reply(204)
        if action == "wait":
            proc = c.get("proc")
            if proc:
                c["out"], c["err"] = proc.communicate()
                c["exit"] = proc.returncode
            return self.reply(200, {"StatusCode": c.get("exit", 0)})
        return self.reply(404, {"message": "not faked"})

    def do_DELETE(self):
        p = urllib.parse.urlparse(self.path).path
        if p.startswith("/volumes/"):
            VOLUMES.pop(p.split("/")[-1], None)
            return self.reply(204)
        cid, _, c = self.container(p)
        CONTAINERS.pop(cid, None)
        if c and c.get("proc") and c["proc"].poll() is None:
            c["proc"].kill()
            c["proc"].wait()
        return self.reply(204)


class Server(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


def main():
    if len(sys.argv) != 2:
        print(__doc__, file=sys.stderr)
        sys.exit(2)
    # The helper runs directly on the host. Refuse existing paths and restrict the socket.
    os.umask(0o077)
    Server(sys.argv[1], Handler).serve_forever()


if __name__ == "__main__":
    main()
