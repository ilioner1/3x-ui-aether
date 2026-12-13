import base64
import json
import pathlib
import socket
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.request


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


def wait_log(process, log, message):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if message in log.read_text(encoding="utf-8"):
            return
        if process.poll() is not None:
            raise RuntimeError(f"Supervisor exited before reporting {message}")
        time.sleep(0.1)
    raise RuntimeError(f"Supervisor did not report {message}: {log.read_text(encoding='utf-8')}")


def make_aether(path):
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
    return aether


def main():
    panel = pathlib.Path(sys.argv[1]).resolve(strict=True)
    xray = pathlib.Path(sys.argv[2]).resolve(strict=True)
    with tempfile.TemporaryDirectory() as root:
        path = pathlib.Path(root)
        work = path / "work"
        work.mkdir(mode=0o700)
        aether = make_aether(path)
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
                CREATE TABLE delegated_admins (id INTEGER, quota_bytes INTEGER, enabled INTEGER, group_id INTEGER, used_bytes INTEGER);
                CREATE TABLE delegated_inbound_grants(group_id INTEGER, inbound_id INTEGER);
                CREATE TABLE delegated_groups (id INTEGER);
                CREATE TABLE delegated_clients (id INTEGER, admin_id INTEGER);
                INSERT INTO clients VALUES (4, 'old-subscription');
                INSERT INTO inbounds VALUES (9, 'old-inbound');
                INSERT INTO client_inbounds VALUES (4, 9);
            """)
        with sqlite3.connect(database) as db:
            db.executescript("""
                ALTER TABLE inbounds ADD COLUMN listen TEXT;
                ALTER TABLE inbounds ADD COLUMN port INTEGER;
                ALTER TABLE inbounds ADD COLUMN protocol TEXT;
                ALTER TABLE inbounds ADD COLUMN settings TEXT;
                ALTER TABLE inbounds ADD COLUMN stream_settings TEXT;
                ALTER TABLE inbounds ADD COLUMN sniffing TEXT;
                ALTER TABLE inbounds ADD COLUMN disable_flow INTEGER;
                ALTER TABLE inbounds ADD COLUMN node_id INTEGER;
                ALTER TABLE inbounds ADD COLUMN enable INTEGER;
                ALTER TABLE delegated_clients ADD COLUMN client_id INTEGER;
                ALTER TABLE clients ADD COLUMN email TEXT;
                ALTER TABLE clients ADD COLUMN uuid TEXT;
                ALTER TABLE clients ADD COLUMN password TEXT;
                ALTER TABLE clients ADD COLUMN reverse TEXT;
                ALTER TABLE clients ADD COLUMN auth TEXT;
                ALTER TABLE clients ADD COLUMN enable INTEGER;
                ALTER TABLE clients ADD COLUMN expiry_time INTEGER;
                ALTER TABLE clients ADD COLUMN total_gb INTEGER;
                ALTER TABLE client_inbounds ADD COLUMN flow_override TEXT;
                CREATE TABLE client_traffics (email TEXT, enable INTEGER, expiry_time INTEGER, total INTEGER, up INTEGER, down INTEGER);
                CREATE TABLE client_global_traffics (email TEXT, updated_at INTEGER, up INTEGER, down INTEGER);
                UPDATE clients SET email='existing', uuid='fb365277-c29a-4643-a291-4d204759806a', enable=1 WHERE id=4;
                INSERT INTO clients (id,sub_id,email,uuid,enable,total_gb) VALUES
                    (5,'old-subscription','spent','7fe756d2-8e42-4cc7-8cca-86d5f57e432b',1,5);
                INSERT INTO client_traffics VALUES ('spent',1,0,5,4,1);
                INSERT INTO client_inbounds (client_id,inbound_id) VALUES (4,10),(5,10);
                INSERT INTO inbounds (id,tag,listen,protocol,settings,enable) VALUES
                    (10,'legacy-vless','127.0.0.1','vless','{"decryption":"none","clients":[{"email":"stale"}]}',1);
                CREATE TABLE outbound_subscriptions (enabled INTEGER);
                CREATE TABLE inbound_fallbacks (id INTEGER, child_id INTEGER);
                CREATE TABLE hosts (inbound_id INTEGER);
                CREATE TABLE client_external_links (client_id INTEGER);
                ALTER TABLE delegated_clients ADD COLUMN initial_email TEXT;
                ALTER TABLE clients ADD COLUMN limit_hwid INTEGER;
                ALTER TABLE clients ADD COLUMN security TEXT;
                ALTER TABLE inbounds ADD COLUMN remark TEXT;
                ALTER TABLE inbounds ADD COLUMN share_addr_strategy TEXT;
                ALTER TABLE inbounds ADD COLUMN share_addr TEXT;
                ALTER TABLE inbounds ADD COLUMN exclude_from_sub INTEGER;
                ALTER TABLE inbounds ADD COLUMN sub_sort_index INTEGER;
                UPDATE inbounds SET exclude_from_sub=1 WHERE id=9;
                UPDATE inbounds SET listen='0.0.0.0', remark='Existing VLESS',
                    stream_settings='{"network":"tcp","security":"none"}' WHERE id=10;
                INSERT INTO settings VALUES (2,'subPath','/old-links/');
                INSERT INTO settings VALUES (3,'webBasePath','/old-panel/');
                CREATE TABLE nodes (id INTEGER);
                UPDATE inbounds SET listen='127.0.0.1', protocol='mixed',
                    settings='{"auth":"noauth"}', enable=1 WHERE id=9;
            """)
            db.execute("UPDATE inbounds SET port=? WHERE id=9", (port,))
            other_port = available_port()
            while other_port == port:
                other_port = available_port()
            db.execute("UPDATE inbounds SET port=? WHERE id=10", (other_port,))
            template = json.loads(original)
            template["inbounds"] = []
            template["routing"]["rules"][0]["inboundTag"] = ["old-inbound"]
            template["routing"]["rules"].append({
                "type": "field", "inboundTag": ["old-inbound"], "outboundTag": "no-such-outbound",
                "enabled": False, "comment": "must stay stored but never applied",
            })
            db.execute("INSERT INTO settings VALUES (1,'xrayTemplateConfig',?)", (json.dumps(template),))
        subprocess.run([panel, "check-xray-from-sqlite", database, xray], check=True, timeout=30)
        with sqlite3.connect(database) as db:
            assert json.loads(db.execute("SELECT value FROM settings WHERE id=1").fetchone()[0]) == template
        staged = path / "candidate"
        stage = [panel, "stage-upgrade", database, xray, config, staged]
        subprocess.run(stage, check=True, timeout=30)
        subprocess.run([panel, "compare-sqlite", database, staged / "x-ui.db"], check=True, timeout=30)
        assert (staged / "xray-source.json").read_bytes() == original
        assert subprocess.run(stage, timeout=30).returncode != 0
        from_db = path / "from-db"
        subprocess.run([panel, "stage-upgrade-from-sqlite", database, xray, from_db], check=True, timeout=30)
        subprocess.run([panel, "compare-sqlite", database, from_db / "x-ui.db"], check=True, timeout=30)
        generated = json.loads((from_db / "xray-source.json").read_text(encoding="utf-8"))
        assert generated["inbounds"][1]["tag"] == "legacy-vless"
        assert generated["routing"]["rules"] == [template["routing"]["rules"][0]]
        frontend = path / "frontend"
        frontend.mkdir()
        for name in ("index.html", "login.html"):
            (frontend / name).write_text("<html><head></head><body></body></html>", encoding="utf-8")
        with socket.socket() as reserve_panel, socket.socket() as reserve_sub:
            reserve_panel.bind(("127.0.0.1", 0))
            reserve_sub.bind(("127.0.0.1", 0))
            panel_port = reserve_panel.getsockname()[1]
            sub_port = reserve_sub.getsockname()[1]
        args = [
            panel, "serve-integrated", from_db / "x-ui.db", frontend, "vpn.example.test",
            str(panel_port), str(sub_port), xray, aether, path / "aether-state", work,
        ]
        log = path / "supervisor.log"
        with log.open("w", encoding="utf-8") as writer, subprocess.Popen(
            args, stdout=writer, stderr=subprocess.STDOUT,
        ) as runtime:
            try:
                wait_log(runtime, log, "Rust subscriptions listening")
                browser = urllib.request.build_opener(urllib.request.ProxyHandler({}))
                with browser.open(f"http://127.0.0.1:{panel_port}/old-panel/csrf-token", timeout=5) as response:
                    assert json.load(response)["success"]
                with browser.open(f"http://127.0.0.1:{sub_port}/old-links/old-subscription", timeout=5) as response:
                    links = base64.b64decode(response.read(), validate=True).decode().splitlines()
                    assert links == [
                        f"vless://fb365277-c29a-4643-a291-4d204759806a@vpn.example.test:{other_port}"
                        "?encryption=none&security=none&type=tcp#Existing%20VLESS"
                    ], links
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
                assert prepared["routing"]["rules"] == [template["routing"]["rules"][0]]
                assert prepared["inbounds"][0]["tag"] == "old-inbound"
                assert prepared["inbounds"][1]["settings"]["clients"] == [
                    {"email": "existing", "id": "fb365277-c29a-4643-a291-4d204759806a"},
                ]
                assert prepared["outbounds"][1]["tag"] == "masque-psiphon"
                assert prepared["outbounds"][1]["protocol"] == "socks"
                with socket.socket() as occupied:
                    occupied.bind(("127.0.0.1", 0))
                    occupied.listen()
                    unavailable = occupied.getsockname()[1]
                    with sqlite3.connect(from_db / "x-ui.db") as db:
                        db.execute("UPDATE inbounds SET port=? WHERE id=9", (unavailable,))
                    runtime.send_signal(signal.SIGHUP)
                    wait_log(runtime, log, "previous configuration restored")
                    with wait_ready(runtime, port):
                        pass
                restored = json.loads((work / "config.json").read_text(encoding="utf-8"))
                assert restored["inbounds"][0]["port"] == port
                assert restored["routing"] == prepared["routing"]
                next_port = available_port()
                with sqlite3.connect(from_db / "x-ui.db") as db:
                    db.execute("UPDATE inbounds SET port=? WHERE id=9", (next_port,))
                runtime.send_signal(signal.SIGHUP)
                wait_log(runtime, log, "Reload applied from SQLite")
                with wait_ready(runtime, next_port):
                    pass
            finally:
                runtime.terminate()
                try:
                    runtime.wait(timeout=12)
                except subprocess.TimeoutExpired:
                    runtime.kill()
                    runtime.wait()
                    raise
            assert runtime.returncode == 0
            rendered = json.loads((work / "config.json").read_text(encoding="utf-8"))
            bridge_port = rendered["outbounds"][1]["settings"]["servers"][0]["port"]
            for closed in (panel_port, sub_port, next_port, bridge_port):
                with socket.socket() as probe:
                    probe.settimeout(1)
                    assert probe.connect_ex(("127.0.0.1", closed)) != 0, closed


if __name__ == "__main__":
    main()
