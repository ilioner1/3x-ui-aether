#!/usr/bin/env python3
"""Restore the original Bond core and extend its installed MASQUE peer list."""

import fcntl
import ipaddress
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time


def systemctl(*args):
    return subprocess.check_output(["systemctl", *args], text=True).strip()


def service_command(unit):
    pid = int(systemctl("show", unit, "-p", "MainPID", "--value"))
    if pid <= 0 or systemctl("is-active", unit) != "active":
        raise ValueError(f"{unit} is not running")
    argv = Path(f"/proc/{pid}/cmdline").read_bytes().rstrip(b"\0").split(b"\0")
    return [os.fsdecode(arg) for arg in argv]


def merged_peers(existing, bundled):
    def addresses(data):
        for raw in data.decode("utf-8").splitlines():
            line = raw.partition("#")[0].strip()
            if line:
                yield ipaddress.ip_address(line)

    seen = set(addresses(existing))
    additions = list(dict.fromkeys(addr for addr in addresses(bundled) if addr not in seen))
    if not additions:
        return existing, 0
    separator = b"" if not existing or existing.endswith(b"\n") else b"\n"
    return existing + separator + "".join(f"{addr}\n" for addr in additions).encode(), len(additions)


def replace_file(path, data):
    info = path.stat()
    fd, tmp = tempfile.mkstemp(prefix=f".{path.name}-", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as handle:
            os.fchown(handle.fileno(), info.st_uid, info.st_gid)
            os.fchmod(handle.fileno(), stat.S_IMODE(info.st_mode))
            handle.write(data)
        os.replace(tmp, path)
    finally:
        Path(tmp).unlink(missing_ok=True)


def plan_update(role, directory, argv, bundle):
    python = directory / ".venv/bin/python"
    core = directory / "bond.py"
    if argv[:4] != [str(python), "-u", str(core), role]:
        raise ValueError("Service command does not match a standard Bond installation")
    args = argv[4:]
    if "--cdn-only" in args or (
        "--max-paths" in args and not 1 <= int(args[args.index("--max-paths") + 1]) <= 500
    ):
        raise ValueError("The service uses options outside the original Bond core's supported range")
    changes = {}
    for name in ("bond.py", "aether_transport.py"):
        target = directory / name
        if target.is_symlink() or not target.is_file():
            raise ValueError(f"Expected an installed regular file at {target}")
        data = (bundle / name).read_bytes()
        compile(data, str(target), "exec")
        if target.read_bytes() != data:
            changes[target] = data

    added = 0
    if role == "client":
        if "--aether-mode" not in args or args[args.index("--aether-mode") + 1] != "masque":
            raise ValueError("This update expects an installed MASQUE client")
        target = directory / "peers-masque.txt"
        if (
            "--endpoints" not in args or args[args.index("--endpoints") + 1] != str(target)
            or target.is_symlink() or not target.is_file()
        ):
            raise ValueError(f"Expected the standard installed MASQUE peer file at {target}")
        previous = target.read_bytes()
        updated, added = merged_peers(previous, (bundle / target.name).read_bytes())
        if added:
            changes[target] = updated
    return changes, added


def apply_update(unit, directory, changes, restart):
    backup = Path(tempfile.mkdtemp(prefix=".bond-backup-", dir=directory))
    originals = {}
    for path in changes:
        originals[path] = path.read_bytes()
        shutil.copy2(path, backup / path.name)
    print(f"Backup: {backup}", flush=True)
    written = []
    try:
        for path, data in changes.items():
            replace_file(path, data)
            written.append(path)
        if restart:
            systemctl("restart", unit)
            time.sleep(3)
            systemctl("is-active", unit)
    except (Exception, KeyboardInterrupt):
        for path in reversed(written):
            replace_file(path, originals[path])
        if restart and written:
            systemctl("restart", unit)
        raise


def main():
    if os.geteuid() != 0 or len(sys.argv) != 2:
        raise ValueError("Usage: sudo python3 update-bond.py aether-bond-client[-NAME].service (or gateway)")
    unit = sys.argv[1].removesuffix(".service") + ".service"
    match = re.fullmatch(r"aether-bond-(client|gateway)(-[a-z0-9][a-z0-9_-]*)?\.service", unit)
    if not match:
        raise ValueError("Invalid Bond service name")
    role, suffix = match.groups()
    directory = Path("/opt/aether-bond") / (role + (suffix or ""))
    if directory.resolve() != directory or not directory.is_dir():
        raise ValueError(f"Unknown Bond service directory: {directory}")
    bundle = Path(__file__).resolve().parent
    with (directory / ".bond-update.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        changes, added = plan_update(role, directory, service_command(unit), bundle)
        if not changes:
            print(f"{unit} already has the original core and the bundled peers.")
            return
        restart = any(path.suffix == ".py" for path in changes)
        apply_update(unit, directory, changes, restart)
        print(f"{unit}: added {added} MASQUE peers; " + ("service restarted." if restart else "peer list reloaded by discovery."))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, IndexError, subprocess.CalledProcessError) as exc:
        raise SystemExit(f"Bond update failed: {exc}") from exc
