import json
import pathlib
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time


def available_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_ready(process, port):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"Rust supervisor exited early: {process.returncode}")
        try:
            return socket.create_connection(("127.0.0.1", port), timeout=0.2)
        except OSError:
            time.sleep(0.1)
    raise RuntimeError("Xray did not open its SOCKS inbound")


def main():
    panel = pathlib.Path(sys.argv[1]).resolve(strict=True)
    xray = pathlib.Path(sys.argv[2]).resolve(strict=True)
    with tempfile.TemporaryDirectory() as root:
        path = pathlib.Path(root)
        work = path / "work"
        work.mkdir(mode=0o700)
        aether = path / "aether-test"
        aether.write_text("""#!/usr/bin/env python3
import socket
import sys
import threading

args = sys.argv[1:]
assert "--masque" in args and "--psiphon" in args
ip, port = args[args.index("--psiphon-bind") + 1].rsplit(":", 1)


def reply(sock):
    with sock, sock.makefile("rb") as incoming:
        hello = incoming.read(2)
        if not hello:
            return
        assert hello[0] == 5
        incoming.read(hello[1])
        sock.sendall(bytes([5, 0]))
        head = incoming.read(4)
        if not head:
            return
        if head[3] == 1:
            incoming.read(4)
        elif head[3] == 3:
            incoming.read(incoming.read(1)[0])
        else:
            incoming.read(16)
        incoming.read(2)
        sock.sendall(bytes([5, 0, 0, 1, 127, 0, 0, 1, 0, 0]))
        sock.sendall(incoming.read(5).upper())


with socket.socket() as listener:
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind((ip, int(port)))
    listener.listen()
    while True:
        threading.Thread(target=reply, args=(listener.accept()[0],), daemon=True).start()
""", encoding="utf-8")
        aether.chmod(0o700)
        port = available_port()
        config = path / "source.json"
        config.write_text(json.dumps({
            "log": {"loglevel": "warning"},
            "inbounds": [{
                "tag": "local", "listen": "127.0.0.1", "port": port,
                "protocol": "socks", "settings": {"auth": "noauth"},
            }],
            "outbounds": [
                {"tag": "blocked-default", "protocol": "blackhole"},
                {"tag": "masque-psiphon", "protocol": "aether", "settings": {
                    "uri": "aether://192.0.2.1:1701?protocol=masque&psiphon=chain",
                }},
            ],
            "routing": {"rules": [{
                "type": "field", "inboundTag": ["local"], "outboundTag": "masque-psiphon",
            }]},
        }), encoding="utf-8")
        original = config.read_bytes()
        database = path / "legacy.db"
        with sqlite3.connect(database) as db:
            db.executescript("""
                CREATE TABLE settings (id INTEGER, key TEXT, value TEXT);
                CREATE TABLE users (id INTEGER);
                CREATE TABLE clients (id INTEGER, sub_id TEXT);
                CREATE TABLE inbounds (id INTEGER, tag TEXT);
                CREATE TABLE client_inbounds (client_id INTEGER, inbound_id INTEGER);
                CREATE TABLE delegated_admins (id INTEGER, quota_bytes INTEGER);
                CREATE TABLE delegated_groups (id INTEGER);
                CREATE TABLE delegated_clients (id INTEGER);
                INSERT INTO clients VALUES (4, 'old-subscription');
                INSERT INTO inbounds VALUES (9, 'old-inbound');
                INSERT INTO client_inbounds VALUES (4, 9);
            """)
        staged = path / "candidate"
        stage = [panel, "stage-upgrade", database, xray, config, staged]
        subprocess.run(stage, check=True, timeout=30)
        subprocess.run([panel, "compare-sqlite", database, staged / "x-ui.db"], check=True, timeout=30)
        assert (staged / "xray-source.json").read_bytes() == original
        assert subprocess.run(stage, timeout=30).returncode != 0
        args = [panel, "run-xray", xray, aether, path / "aether-state", work, staged / "xray-source.json"]
        with subprocess.Popen(args) as runtime:
            try:
                with wait_ready(runtime, port) as sock:
                    sock.settimeout(4)
                    with sock.makefile("rb") as incoming:
                        sock.sendall(bytes([5, 1, 0]))
                        assert incoming.read(2) == bytes([5, 0])
                        sock.sendall(bytes([5, 1, 0, 1, 127, 0, 0, 1, 0x7F, 0xBE]))
                        header = incoming.read(4)
                        assert header[:2] == bytes([5, 0]), header
                        lengths = {1: 4, 4: 16}
                        addr_len = incoming.read(1)[0] if header[3] == 3 else lengths[header[3]]
                        incoming.read(addr_len + 2)
                        sock.sendall(b"hello")
                        assert incoming.read(5) == b"HELLO"
                assert config.read_bytes() == original
                prepared = json.loads((work / "config.json").read_text(encoding="utf-8"))
                assert prepared["routing"] == json.loads(original)["routing"]
                assert prepared["outbounds"][1]["tag"] == "masque-psiphon"
                assert prepared["outbounds"][1]["protocol"] == "socks"
            finally:
                runtime.terminate()
                try:
                    runtime.wait(timeout=12)
                except subprocess.TimeoutExpired:
                    runtime.kill()
                    runtime.wait()
                    raise
            assert runtime.returncode == 0


if __name__ == "__main__":
    main()
