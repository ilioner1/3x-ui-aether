"""Local data-plane compatibility and fail-closed checks."""
import contextlib
import hashlib
import json
import pathlib
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import uuid
from runtime_smoke import available_port, wait_ready

HOST = "127.0.0.1"
USER = uuid.uuid4()
PASSWORD = uuid.uuid4().hex


class Echo(socketserver.BaseRequestHandler):
    def handle(self):
        self.server.contacted.set()
        while data := self.request.recv(4096):
            self.request.sendall(data)


@contextlib.contextmanager
def running(binary, config, root):
    path = root / (binary.name + ".json")
    path.write_text(json.dumps(config))
    subprocess.run([binary, "run", "-test", "-c", path], check=True, timeout=10)
    with subprocess.Popen([binary, "run", "-c", path]) as proc:
        try:
            with wait_ready(proc, config["inbounds"][0]["port"]):
                yield
        finally:
            proc.terminate()
            proc.wait(timeout=5)


def transfer(port, header, reply, payload):
    with socket.create_connection((HOST, port), timeout=5) as client:
        client.sendall(header + payload)
        with client.makefile("rb") as reader:
            assert reader.read(len(reply)) == reply
            assert reader.read(len(payload)) == payload


def rejected(port, header):
    with socket.create_connection((HOST, port), timeout=3) as client:
        client.sendall(header + b"forbidden")
        try:
            assert client.recv(1) == b""
        except ConnectionResetError:
            pass


def check(root, echo, core, xray):
    ports = set()
    while len(ports) < 5:
        ports.add(available_port())
    vless, trojan, mixed, local, dead = ports
    target = echo.server_address[1]
    dest = b"\x01" + socket.inet_aton(HOST) + struct.pack("!H", target)
    vhead = b"\0" + USER.bytes + b"\0\1" + dest[-2:] + dest[:-2]
    thead = hashlib.sha224(PASSWORD.encode()).hexdigest().encode() + b"\r\n\1" + dest + b"\r\n"
    http = f"CONNECT {HOST}:{target} HTTP/1.1\r\nHost: localhost\r\n\r\n".encode()
    inbound = lambda name, port, settings: dict(tag=name, listen=HOST, port=port, protocol=name, settings=settings)
    config = {
        "inbounds": [
            inbound("vless", vless, {"clients": [{"id": str(USER)}], "decryption": "none"}),
            inbound("trojan", trojan, {"clients": [{"password": PASSWORD}]}),
            inbound("mixed", mixed, {}),
        ],
        "outbounds": [{"tag": "direct", "protocol": "freedom"}],
    }
    payload = bytes(range(256)) * 512
    with running(core, config, root):
        rejected(vless, b"\0" + uuid.uuid4().bytes + vhead[17:])
        rejected(trojan, b"0" * 56 + thead[56:])
        assert not echo.contacted.is_set()
        transfer(vless, vhead, b"\0\0", payload)
        transfer(trojan, thead, b"", payload)
        transfer(mixed, http, b"HTTP/1.1 200 Connection Established\r\n\r\n", payload)
        client = {
            "inbounds": [inbound("socks", local, {"auth": "noauth"})],
            "outbounds": [{"protocol": "vless", "settings": {"vnext": [{
                "address": HOST, "port": vless,
                "users": [{"id": str(USER), "encryption": "none"}],
            }]}}],
        }
        with running(xray, client, root):
            with socket.create_connection((HOST, local), timeout=5) as s, s.makefile("rb") as reader:
                s.sendall(b"\5\1\0")
                assert reader.read(2) == b"\5\0"
                s.sendall(b"\5\1\0" + dest)
                header = reader.read(4)
                assert header[:2] == b"\5\0"
                reader.read({1: 4, 4: 16}[header[3]] + 2)
                s.sendall(payload)
                assert reader.read(len(payload)) == payload
    echo.contacted.clear()
    config["outbounds"].append({"tag": "missing", "protocol": "socks", "settings": {
        "servers": [{"address": HOST, "port": dead}]}})
    config["routing"] = {"rules": [{"type": "field", "inboundTag": ["vless"], "outboundTag": "missing"}]}
    with running(core, config, root):
        rejected(vless, vhead)
        assert not echo.contacted.wait(0.25)
    for bad in ({"streamSettings": {"security": "reality", "network": "tcp"}},
                {"streamSettings": {"network": "ws"}}):
        config["inbounds"][0].update(bad)
        path = root / "unsupported.json"
        path.write_text(json.dumps(config))
        assert subprocess.run([core, "run", "-test", "-c", path], timeout=5).returncode != 0
    print("PASS native TCP, Xray VLESS client, credentials, SOCKS outage and unsupported transports")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory, socketserver.ThreadingTCPServer((HOST, 0), Echo) as echo:
        echo.contacted = threading.Event()
        threading.Thread(target=echo.serve_forever, daemon=True).start()
        try:
            check(pathlib.Path(directory), echo, *[pathlib.Path(p).resolve(strict=True) for p in sys.argv[1:]])
        finally:
            echo.shutdown()
