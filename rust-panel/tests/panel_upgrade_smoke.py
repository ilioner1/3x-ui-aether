"""Exercise the staged Rust panel with an SQLite database created by the released Go panel."""
import base64
import contextlib
import http.cookiejar
import json
import os
from pathlib import Path
import re
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import urllib.parse

BASE = "/preserved-panel/"
USERNAME = "migration-owner"
PASSWORD = "migration-only test password"
CLIENT = "migration-smoke"
SUB_PATH = "/preserved-sub/"
PUBLIC_HOST = "edge.example.invalid"
SUBSCRIPTION = "preserved-subscription"
UUID = "c083484d-e092-4f41-8000-45bd773d5209"


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def run(*command, **kwargs):
    subprocess.run(command, check=True, timeout=30, **kwargs)


def request(browser, url, data=None, csrf=None):
    headers = {"Accept": "application/json", "X-Requested-With": "XMLHttpRequest"}
    if data is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(data).encode()
    if csrf is not None:
        headers["X-CSRF-Token"] = csrf
    with browser.open(urllib.request.Request(url, data=data, headers=headers), timeout=3) as response:
        payload = json.load(response)
    if not payload.get("success"):
        raise AssertionError(f"Request failed at {url}: {payload}")
    return payload["obj"]


def sign_in(origin, process):
    browser = urllib.request.build_opener(
        urllib.request.ProxyHandler({}),
        urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()),
    )
    base = origin + BASE
    deadline = time.monotonic() + 20
    while True:
        try:
            token = request(browser, base + "csrf-token")
            break
        except urllib.error.HTTPError:
            raise
        except (urllib.error.URLError, TimeoutError):
            if process.poll() is not None or time.monotonic() >= deadline:
                raise
            time.sleep(0.1)
    request(browser, base + "login", {"username": USERNAME, "password": PASSWORD}, token)
    return browser, base


@contextlib.contextmanager
def process(command, log, **kwargs):
    with log.open("wb") as stream:
        child = subprocess.Popen(command, stdout=stream, stderr=subprocess.STDOUT, **kwargs)
        try:
            yield child
        except Exception:
            print(log.read_text(errors="replace")[-12000:], file=sys.stderr)
            raise
        finally:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()


def rust_origin(child, log):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        match = re.search(r"Local panel preview listening on (http://127\.0\.0\.1:\d+)", log.read_text())
        if match:
            return match.group(1)
        if child.poll() is not None:
            break
        time.sleep(0.1)
    raise RuntimeError("Rust panel did not announce a listening address")


def seed_data(database, template_path, sub_port):
    template = json.loads(template_path.read_text())
    outbound = {"tag": "existing-egress", "protocol": "blackhole", "settings": {}}
    routing = {"type": "field", "domain": ["full:upgrade.invalid"], "outboundTag": outbound["tag"]}
    template["outbounds"].append(outbound)
    template["routing"]["rules"].append(routing)
    with contextlib.closing(sqlite3.connect(database)) as connection, connection:
        client = connection.execute(
            "INSERT INTO clients (email, sub_id, uuid, enable, total_gb) VALUES (?, ?, ?, 1, ?)",
            (CLIENT, SUBSCRIPTION, UUID, 1024),
        )
        streams = [
            {"network": "ws", "security": "tls", "wsSettings": {"path": "/preserved-ws", "host": PUBLIC_HOST},
             "tlsSettings": {"serverName": PUBLIC_HOST, "settings": {"fingerprint": "chrome"}}},
            {"network": "tcp", "security": "none", "tcpSettings": {"header": {"type": "http",
             "request": {"path": ["/preserved-http"], "headers": {"Host": ["request.example.invalid"]}},
             "response": {"headers": {"Host": ["response.example.invalid"]}}}}},
        ]
        for index, stream in enumerate(streams, start=1):
            settings = {"decryption": "none", "clients": [
                {"id": UUID, "email": CLIENT, "subId": SUBSCRIPTION, "enable": True, "totalGB": 1024},
            ]}
            inbound = connection.execute(
                """INSERT INTO inbounds (user_id, remark, enable, listen, port, protocol, settings,
                    stream_settings, tag, sniffing, share_addr_strategy, share_addr)
                   VALUES (1, ?, 1, '', ?, 'vless', ?, ?, ?, '{}', 'custom', ?)""",
                (f"Migration {index}", free_port(), json.dumps(settings), json.dumps(stream),
                 f"migration-{index}", PUBLIC_HOST),
            )
            connection.execute(
                "INSERT INTO client_inbounds (client_id, inbound_id, flow_override) VALUES (?, ?, '')",
                (client.lastrowid, inbound.lastrowid),
            )
        connection.execute(
            """INSERT INTO client_traffics (inbound_id,email,enable,up,down,total,reset_count,last_online)
               VALUES (?, ?, 1, 21, 33, 1024, 2, 1700000000000)""",
            (inbound.lastrowid, CLIENT),
        )
        connection.execute(
            "INSERT INTO clients (email, enable, wg_keep_alive_range) VALUES ('migration-orphan', 0, '0')",
        )
        sub_settings = {"subEnable": "true", "subPath": SUB_PATH, "subPort": str(sub_port),
                        "subListen": "127.0.0.1", "subEncrypt": "true"}
        for key, value in sub_settings.items():
            connection.execute("DELETE FROM settings WHERE key=?", (key,))
            connection.execute("INSERT INTO settings (key, value) VALUES (?, ?)", (key, value))
        connection.execute(
            "INSERT INTO settings (key, value) VALUES ('xrayTemplateConfig', ?)",
            (json.dumps(template),),
        )
    return outbound, routing


def verify_candidate(browser, base, outbound, routing):
    clients = request(browser, base + "panel/api/clients/list")
    client = next(record for record in clients if record["email"] == CLIENT)
    assert (client["subId"], client["uuid"], client["totalGB"]) == (SUBSCRIPTION, UUID, 1024)

    token = request(browser, base + "csrf-token")
    config = json.loads(request(browser, base + "panel/api/xray/", {}, token))["xraySetting"]
    assert outbound in config["outbounds"]
    assert routing in config["routing"]["rules"]


def exported_client(browser, base):
    exports = request(browser, base + "panel/api/clients/export")
    row = next(item for item in exports if item["client"]["email"] == CLIENT)
    orphan = next(item for item in exports if item["client"]["email"] == "migration-orphan")
    assert orphan["client"]["enable"] is False
    assert orphan["client"]["keepAlive"] == 0
    assert orphan["inboundIds"] is None
    assert "traffic" not in orphan
    assert row["client"]["id"] == UUID
    assert row["client"]["subId"] == SUBSCRIPTION
    assert len(row["inboundIds"]) == 2
    assert row["traffic"] == {"up": 21, "down": 33, "resetCount": 2, "lastOnline": 1700000000000}
    return exports


def subscription_at(origin):
    request = urllib.request.Request(origin + SUB_PATH + SUBSCRIPTION, headers={"Accept": "text/plain"})
    deadline = time.monotonic() + 10
    while True:
        try:
            with urllib.request.urlopen(request, timeout=3) as response:
                body = base64.b64decode(response.read(), validate=True).decode()
            break
        except urllib.error.URLError as error:
            if not isinstance(error.reason, ConnectionRefusedError) or time.monotonic() >= deadline:
                raise
            time.sleep(0.1)
    links = body.splitlines()
    assert len(links) == 2, f"Expected both inbounds in the subscription: {links}"
    assert all(link.startswith(f"vless://{UUID}@{PUBLIC_HOST}:") for link in links), links
    return body


def check_restricted_owner(rust, candidate, frontend, xray, log):
    command = [rust, "create-restricted-owner", candidate, "delegated-office", "office-owner"]
    created = subprocess.run(command, check=True, capture_output=True, timeout=30)
    account = json.loads(created.stdout)
    assert account["id"] > 0 and account["loginSlug"] == "delegated-office"
    assert account["username"] == "office-owner" and len(account["password"]) == 32
    duplicate = subprocess.run(command, capture_output=True, timeout=30)
    assert duplicate.returncode != 0 and not duplicate.stdout

    with process([rust, "serve-migration-preview", candidate, frontend, xray], log) as child:
        origin = rust_origin(child, log)
        base = origin + BASE
        api = base + "restricted/api/"
        adapter = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        credentials = {key: account[key] for key in ("username", "password")}
        login = urllib.request.Request(
            api + "login/" + account["loginSlug"],
            data=json.dumps(credentials).encode(),
            headers={"Content-Type": "application/json"},
        )
        with adapter.open(login, timeout=10) as response:
            token = json.load(response)["token"]
            assert response.headers["Cache-Control"] == "no-store"
        headers = {"Authorization": f"Bearer {token}"}
        with adapter.open(urllib.request.Request(api + "admins", headers=headers), timeout=5) as response:
            assert isinstance(json.load(response), list)
        form = b"xraySetting=%7B%22routing%22%3A%7B%22rules%22%3A%5B%5D%7D%7D"
        mint = b"name=escape-test&scope=admin&expiresAt=0"
        for method, endpoint, data, status in (
            ("POST", api + "api-tokens", mint, 403),
            ("GET", api + "inbounds", None, 403),
            ("GET", api + "outbounds", None, 403),
            ("GET", api + "routing", None, 403),
            ("POST", api + "routing", form, 403),
            ("GET", base + "panel/api/setting/apiTokens", None, 401),
            ("POST", base + "panel/api/setting/apiTokens/create", mint, 401),
            ("POST", base + "panel/api/setting/apiTokens/setEnabled/1", b"enabled=true", 401),
            ("GET", base + "panel/api/inbounds/list", None, 401),
            ("POST", base + "panel/api/inbounds/add", b"remark=escape-test", 401),
            ("GET", base + "panel/api/xray/getDefaultJsonConfig", None, 401),
            ("POST", base + "panel/api/xray/", b"", 401),
            ("POST", base + "panel/api/xray/update", form, 401),
        ):
            attempt = urllib.request.Request(endpoint, data=data, headers=headers, method=method)
            try:
                adapter.open(attempt, timeout=5)
            except urllib.error.HTTPError as error:
                assert error.code == status, (method, endpoint, error.code)
            else:
                raise AssertionError(f"Restricted owner accessed {method} {endpoint}")


def exercise_native(rust, candidate, frontend, template, root):
    import concurrent.futures
    import socketserver
    import threading
    import uuid
    from core_smoke import Echo, transfer, rejected
    from runtime_smoke import wait_log, make_aether

    core = rust.with_name("xui-core")
    run(core, "run", "-test", "-c", template)
    config = json.loads(template.read_text())
    ports = set()
    while len(ports) < 3:
        ports.add(free_port())
    panel, sub, port = ports
    config["outbounds"].append({"tag": "local-test", "protocol": "freedom"})
    config["routing"]["rules"].insert(1, {"type": "field", "inboundTag": ["migration-1"],
                                          "outboundTag": "local-test"})
    with sqlite3.connect(candidate) as db:
        db.execute("UPDATE settings SET value=? WHERE key='xrayTemplateConfig'", (json.dumps(config),))
        db.execute("UPDATE inbounds SET enable=0 WHERE tag!='migration-1'")
        db.execute("""UPDATE inbounds SET listen='127.0.0.1',port=?,stream_settings=? WHERE tag='migration-1'""",
                   (port, json.dumps({"network": "tcp", "security": "none"})))
        inbound = db.execute("SELECT id FROM inbounds WHERE tag='migration-1'").fetchone()[0]
    work = root / "work"
    work.mkdir(mode=0o700)
    log = root / "managed.log"
    command = [rust, "serve-native", candidate, "-", PUBLIC_HOST, str(panel), str(sub),
               core, make_aether(root), root / "state", work]
    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Echo) as echo, process(command, log) as child:
        echo.contacted = threading.Event()
        threading.Thread(target=echo.serve_forever, daemon=True).start()
        browser, base = sign_in(f"http://127.0.0.1:{panel}", child)
        def header(user):
            return (b"\0" + uuid.UUID(user).bytes + b"\0\1" + echo.server_address[1].to_bytes(2, "big")
                    + b"\1\x7f\0\0\1")
        def stats(email):
            return request(browser, base + "panel/api/clients/traffic/" + email)
        with concurrent.futures.ThreadPoolExecutor(8) as pool:
            calls = [pool.submit(transfer, port, header(UUID), b"\0\0", b"abcd") for _ in range(8)]
            for call in calls:
                call.result()
        counters = stats(CLIENT)
        assert (counters["up"], counters["down"]) == (53, 65), counters
        with sqlite3.connect(candidate) as db:
            db.execute("INSERT INTO delegated_groups(id,name) VALUES(101,'lab')")
            db.execute("""INSERT INTO delegated_admins(id,username,password_hash,group_id,enabled,quota_bytes,used_bytes,session_epoch)
                          VALUES(101,'lab','disabled-test-hash',101,1,10,0,1)""")
            db.execute("""INSERT INTO delegated_clients(admin_id,client_id,initial_email,label,used_bytes)
                          SELECT 101,id,email,'test',0 FROM clients WHERE email=?""",(CLIENT,))
        rejected(port, header(UUID))
        with sqlite3.connect(candidate) as db:
            db.execute("INSERT INTO delegated_inbound_grants(group_id,inbound_id) VALUES(101,?)",(inbound,))
        transfer(port, header(UUID), b"\0\0", b"hello")
        rejected(port, header(UUID))
        with sqlite3.connect(candidate) as db:
            assert db.execute("SELECT used_bytes FROM delegated_admins WHERE id=101").fetchone()==(10,)
            assert db.execute("SELECT used_bytes FROM delegated_clients WHERE admin_id=101").fetchone()==(10,)
            db.execute("UPDATE delegated_admins SET quota_bytes=50 WHERE id=101")
        transfer(port, header(UUID), b"\0\0", b"hello")
        with sqlite3.connect(candidate) as db:
            db.execute("DELETE FROM delegated_inbound_grants WHERE group_id=101")
        rejected(port, header(UUID))
        print("PASS delegated grant, atomic client/admin ledger, exhaustion, top-up and revocation")
        user = str(uuid.uuid4())
        request(browser, base + "panel/api/clients/add", {
            "client": {"email": "limited", "id": user, "totalGB": 10}, "inboundIds": [inbound]},
            request(browser, base + "csrf-token"))
        wait_log(child, log, "Reload applied from SQLite")
        transfer(port, header(user), b"\0\0", b"hello")
        rejected(port, header(user))
        assert stats("limited")["up"] == stats("limited")["down"] == 5
        with browser.open(base + "panel/", timeout=5) as response:
            html = response.read().decode()
            assert "مدیریت سرور" in html and CLIENT in html and "limited" in html
            assert "<script" not in html
        def submit(action, data):
            data["csrf"] = request(browser, base + "csrf-token")
            with browser.open(base + "native/" + action, urllib.parse.urlencode(data).encode(), timeout=12) as response:
                return response.read().decode()
        assert "ورود به پنل" in submit("manage", {"op": "logout"})
        time.sleep(1.1)
        assert "مدیریت سرور" in submit("login", {"username": USERNAME, "password": PASSWORD})
        page = submit("manage", {"op": "inbound", "listen": "127.0.0.1", "protocol": "vless",
                                 "tag": "rust-web", "port": free_port(), "stream": '{"network":"tcp"}'})
        assert "rust-web" in page
        page = submit("manage", {"op": "create", "email": "web-user", "inbound": inbound, "limit": 200})
        assert "web-user" in page
        assert "web-user" not in submit("manage", {"op": "delete", "email": "web-user", "confirm": "web-user"})
        page = submit("manage", {"op":"inbound","listen":"127.0.0.1","protocol":"shadowsocks",
                                 "tag":"rust-ss","port":free_port(),"stream":'{"network":"tcp"}'})
        assert "rust-ss" in page
        with sqlite3.connect(candidate) as db:
            ss_id = db.execute("SELECT id FROM inbounds WHERE tag='rust-ss'").fetchone()[0]
        page = submit("manage", {"op":"create","email":"ss-user","inbound":ss_id,"limit":4096})
        assert "ss-user" in page
        data = {"op":"aether","tag":"peer-test","inbound":ss_id,
                "uri":"aether://192.0.2.1:1701?protocol=masque&psiphon=chain"}
        page = submit("manage", dict(data))
        assert "peer-test" in page
        try:
            submit("manage", dict(data,tag="peer-unwanted"))
        except urllib.error.HTTPError as error:
            assert error.code == 409
        else:
            raise AssertionError("second route for inbound was accepted")
        with sqlite3.connect(candidate) as db:
            cfg = json.loads(db.execute("SELECT value FROM settings WHERE key='xrayTemplateConfig'").fetchone()[0])
            assert [o["tag"] for o in cfg["outbounds"] if o["protocol"]=="aether"] == ["peer-test"]
            assert cfg["routing"]["rules"][-1] == {"type":"field","inboundTag":["rust-ss"],"outboundTag":"peer-test"}
        print("PASS atomic Aether pairing and duplicate-route rejection")
        echo.shutdown()
        print("PASS server-rendered console login, logout, inbound creation and client lifecycle")
    print("PASS native SQLite supervisor: concurrent usage, API create, automatic reload and hard quota")


def test_upgrade(rust, legacy, frontend, template):
    with tempfile.TemporaryDirectory(prefix="xui-upgrade-") as directory:
        root = Path(directory)
        database_dir = root / "legacy-db"
        database_dir.mkdir()
        (root / "log").mkdir()
        port = free_port()
        sub_port = free_port()
        environment = dict(
            os.environ,
            XUI_DB_TYPE="sqlite",
            XUI_DB_FOLDER=str(database_dir),
            XUI_BIN_FOLDER=str(legacy.parent / "bin"),
            XUI_LOG_FOLDER=str(root / "log"),
            XUI_PORT=str(port),
        )
        run(
            legacy, "setting", "-username", USERNAME, "-password", PASSWORD,
            "-webBasePath", BASE, "-listenIP", "127.0.0.1", "-port", str(port),
            env=environment, cwd=root,
        )
        databases = list(database_dir.glob("*.db"))
        assert len(databases) == 1, f"Expected a database created by x-ui, found {databases}"
        source = databases[0]
        candidate = root / "candidate.db"
        legacy_origin = f"http://127.0.0.1:{port}"

        with process([legacy], root / "legacy-before.log", env=environment, cwd=root) as child:
            sign_in(legacy_origin, child)

        outbound, routing = seed_data(source, template, sub_port)
        run(rust, "stage-sqlite", source, candidate)
        run(rust, "compare-sqlite", source, candidate)
        log = root / "rust.log"
        with process([rust, "serve-preview", candidate, frontend], log) as child:
            browser, base = sign_in(rust_origin(child, log), child)
            verify_candidate(browser, base, outbound, routing)
            rust_export = exported_client(browser, base)
            rust_stats = request(browser, base + "panel/api/clients/traffic/" + CLIENT)
        run(rust, "compare-sqlite", source, candidate)
        check_restricted_owner(rust, candidate, frontend, legacy.parent / "bin/xray-linux-amd64", log)

        with process([legacy], root / "legacy-after.log", env=environment, cwd=root) as child:
            browser, base = sign_in(legacy_origin, child)
            legacy_export = exported_client(browser, base)
            legacy_stats = request(browser, base + "panel/api/clients/traffic/" + CLIENT)
            legacy_body = subscription_at(f"http://127.0.0.1:{sub_port}")

        assert rust_stats == legacy_stats, (rust_stats, legacy_stats)
        assert rust_export == legacy_export, (rust_export, legacy_export)

        with process([rust, "serve-subscriptions-preview", candidate, PUBLIC_HOST], log) as child:
            rust_body = subscription_at(rust_origin(child, log))
        assert rust_body == legacy_body, f"Subscription differs: {rust_body!r} != {legacy_body!r}"
        exercise_native(rust, candidate, frontend, template, root)
        print("Released Go panel authenticated before and after staging. Rust retained the client, outbound and rule.")


if __name__ == "__main__":
    test_upgrade(*(Path(argument).resolve() for argument in sys.argv[1:]))
