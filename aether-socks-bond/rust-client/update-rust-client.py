#!/usr/bin/env python3
"""Switch an installed MASQUE Bond client to the verified Rust build."""

import fcntl
import hashlib
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time

RELEASE = "bond-rust-client-v0.1.0"
BASE = f"https://github.com/ilioner1/3x-ui-aether/releases/download/{RELEASE}"
ASSET = "aether-bond-rust-linux-amd64"
READY = re.compile(r"^Path online .*transport=WARP/masque$", re.M)


def run(*args, capture=True):
    return subprocess.check_output(args, text=True).strip() if capture else subprocess.check_call(args)


def unit_property(unit, name):
    return run("systemctl", "show", unit, "-p", name, "--value")


def installed_args(unit, directory):
    pid = int(unit_property(unit, "MainPID"))
    if pid <= 0 or unit_property(unit, "ActiveState") != "active":
        raise RuntimeError("Start the existing Python tunnel before applying the Rust update.")
    argv = Path(f"/proc/{pid}/cmdline").read_bytes().rstrip(b"\0").split(b"\0")
    argv = [os.fsdecode(arg) for arg in argv]
    expected = [str(directory / ".venv/bin/python"), "-u", str(directory / "bond.py"), "client"]
    if argv[:4] != expected:
        raise RuntimeError("The live service does not use a supported Python Bond command.")
    args = argv[4:]
    def value(flag):
        try:
            return args[args.index(flag) + 1]
        except (IndexError, ValueError):
            return None
    if value("--aether-mode") != "masque" or not all(value(flag) for flag in (
        "--aether-bin", "--aether-state", "--endpoints",
    )):
        raise RuntimeError("This update requires an existing MASQUE Bond client.")
    if "--cdn-only" in args or (value("--max-paths") and int(value("--max-paths")) > 500):
        raise RuntimeError("The current service uses options outside the Rust client's supported range.")
    return argv[3:]


def unit_arg(value):
    if any(ord(char) < 32 or ord(char) == 127 for char in value):
        raise ValueError("Invalid control character in service arguments.")
    escaped = value.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%").replace("$", "$$")
    return '"' + escaped + '"'


def wait_for_masque(unit, previous_run, timeout=100):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        active = unit_property(unit, "ActiveState")
        if active == "failed":
            break
        invocation = unit_property(unit, "InvocationID")
        if active == "active" and invocation and invocation != previous_run and int(invocation, 16):
            logs = run("journalctl", "--no-pager", "-o", "cat", f"_SYSTEMD_INVOCATION_ID={invocation}")
            if READY.search(logs):
                return
        time.sleep(2)
    raise RuntimeError("No authenticated MASQUE path opened after the Rust restart.")


def fetch_binary(directory):
    if platform.machine() not in ("x86_64", "amd64"):
        raise RuntimeError("The published Rust binary requires Linux amd64.")
    binary = directory / ASSET
    checksum = directory / f"{ASSET}.sha256"
    for file in (binary, checksum):
        run("curl", "-fsSL", "--retry", "3", "--connect-timeout", "10",
            "--max-time", "120", f"{BASE}/{file.name}", "-o", str(file), capture=False)
    expected = checksum.read_text().split()[0]
    if not re.fullmatch(r"[a-f0-9]{64}", expected) or hashlib.sha256(binary.read_bytes()).hexdigest() != expected:
        raise RuntimeError("Binary checksum failed.")
    binary.chmod(0o755)
    run(str(binary), "client", "--help")
    return binary


def main():
    if os.geteuid() != 0:
        raise RuntimeError("Run as root or with sudo.")
    rollback = len(sys.argv) > 1 and sys.argv[1] == "--rollback"
    args = sys.argv[2:] if rollback else sys.argv[1:]
    if len(args) > 1:
        raise ValueError("Usage: update-rust-client.py [--rollback] [aether-bond-client-NAME.service]")
    unit = args[0] if args else "aether-bond-client-babat.service"
    if not re.fullmatch(r"aether-bond-client(?:-[a-z0-9][a-z0-9_-]{0,31})?\.service", unit):
        raise ValueError("Expected the name of an installed Bond client service.")
    directory = Path("/opt/aether-bond") / unit.removeprefix("aether-bond-").removesuffix(".service")
    if directory.resolve() != directory or not directory.is_dir():
        raise RuntimeError(f"Unknown Bond service directory: {directory}")
    dropin = Path("/etc/systemd/system") / f"{unit}.d" / "99-aether-bond-rust.conf"
    binary = directory / "aether-bond-rust-0.1.0"
    with (directory / ".bond-update.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if rollback:
            if not dropin.is_file():
                print("There is no Rust override for this service.")
                return
            dropin.unlink()
            run("systemctl", "daemon-reload", capture=False)
            run("systemctl", "restart", unit, capture=False)
            print(f"{unit} switched back to its original Python configuration.")
            return
        if dropin.exists():
            print(f"{unit} already has the Rust override.")
            return
        command = installed_args(unit, directory)
        before = unit_property(unit, "InvocationID")
        with tempfile.TemporaryDirectory(prefix=".rust-install-", dir=directory) as tmp:
            src = fetch_binary(Path(tmp))
            shutil.copyfile(src, Path(tmp) / "binary")
            staged = Path(tmp) / "binary"
            staged.chmod(0o755)
            os.replace(staged, binary)
        dropin.parent.mkdir(parents=True, exist_ok=True)
        started = False
        try:
            with dropin.open("x") as config:
                started = True
                os.fchmod(config.fileno(), stat.S_IRUSR | stat.S_IWUSR)
                cmd = " ".join(unit_arg(arg) for arg in (str(binary), *command))
                config.write(f"[Service]\nExecStart=\nExecStart={cmd}\n")
            run("systemctl", "daemon-reload", capture=False)
            run("systemctl", "restart", unit, capture=False)
            print("Waiting for an authenticated MASQUE path...", flush=True)
            wait_for_masque(unit, before)
        except (Exception, KeyboardInterrupt):
            if started:
                print("Rust update failed; restoring Python.", file=sys.stderr, flush=True)
                dropin.unlink(missing_ok=True)
                run("systemctl", "daemon-reload", capture=False)
                run("systemctl", "restart", unit, capture=False)
            raise
        print(f"{unit} is running on Rust and has an authenticated MASQUE path.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ValueError, subprocess.CalledProcessError, KeyboardInterrupt) as error:
        raise SystemExit(f"Bond Rust updater: {error}") from None
