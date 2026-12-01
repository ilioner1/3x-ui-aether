"""Exercise the staged Rust panel with an SQLite database created by the released Go panel."""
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

BASE = "/preserved-panel/"
USERNAME = "migration-owner"
PASSWORD = "migration-only test password"
CLIENT = "migration-smoke"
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


def seed_data(database, template_path):
    template = json.loads(template_path.read_text())
    outbound = {"tag": "existing-egress", "protocol": "blackhole", "settings": {}}
    routing = {"type": "field", "domain": ["full:upgrade.invalid"], "outboundTag": outbound["tag"]}
    template["outbounds"].append(outbound)
    template["routing"]["rules"].append(routing)
    with contextlib.closing(sqlite3.connect(database)) as connection, connection:
        connection.execute(
            "INSERT INTO clients (email, sub_id, uuid, enable, total_gb) VALUES (?, ?, ?, 1, ?)",
            (CLIENT, SUBSCRIPTION, UUID, 1024),
        )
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


def test_upgrade(rust, legacy, frontend, template):
    with tempfile.TemporaryDirectory(prefix="xui-upgrade-") as directory:
        root = Path(directory)
        database_dir = root / "legacy-db"
        database_dir.mkdir()
        (root / "log").mkdir()
        port = free_port()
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

        outbound, routing = seed_data(source, template)
        run(rust, "stage-sqlite", source, candidate)
        run(rust, "compare-sqlite", source, candidate)
        log = root / "rust.log"
        with process([rust, "serve-preview", candidate, frontend], log) as child:
            browser, base = sign_in(rust_origin(child, log), child)
            verify_candidate(browser, base, outbound, routing)
        run(rust, "compare-sqlite", source, candidate)

        with process([legacy], root / "legacy-after.log", env=environment, cwd=root) as child:
            sign_in(legacy_origin, child)
        print("Released Go panel authenticated before and after staging. Rust retained the client, outbound and rule.")


if __name__ == "__main__":
    test_upgrade(*(Path(argument).resolve() for argument in sys.argv[1:]))
