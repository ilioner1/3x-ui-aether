"""Compare the original and Rust clients against one loopback Python gateway."""

import argparse
import asyncio
import contextlib
import json
import os
from pathlib import Path
import socket
import signal
import subprocess
import sys
import tempfile
import time

CHUNK = b"".join(index.to_bytes(4, "big") for index in range(4096))
TOKEN = "fixture_bond_token_for_loopback_00000000"


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


async def echo(reader, writer):
    try:
        while payload := await reader.read(16384):
            writer.write(payload)
            await writer.drain()
        writer.write_eof()
        await writer.drain()
    finally:
        writer.close()
        await writer.wait_closed()


@contextlib.asynccontextmanager
async def running(command, path):
    with path.open("wb") as log:
        proc = await asyncio.create_subprocess_exec(
            *map(str, command), stdout=log, stderr=log, start_new_session=True,
            env={**os.environ, "BOND_TOKEN": TOKEN, "PYTHONUNBUFFERED": "1"},
        )
        try:
            yield proc
        except BaseException:
            print(path.read_text(errors="replace")[-4000:], file=sys.stderr)
            raise
        finally:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGTERM)
            try:
                await asyncio.wait_for(proc.wait(), 4)
            except TimeoutError:
                proc.kill()
                await proc.wait()


async def wait_log(proc, path, text, count=1):
    async with asyncio.timeout(60):
        while path.read_text(errors="replace").count(text) < count:
            if proc.returncode is not None:
                raise RuntimeError(f"Exited {proc.returncode}: {path}")
            await asyncio.sleep(0.1)


def rss_kib(pid):
    fields = Path(f"/proc/{pid}/status").read_text().splitlines()
    return int(next(line.split()[1] for line in fields if line.startswith("VmRSS:")))


async def transfer(socks_port, target_port, chunks):
    reader, writer = await asyncio.open_connection("127.0.0.1", socks_port)
    try:
        writer.write(b"\x05\x01\x00")
        await writer.drain()
        assert await reader.readexactly(2) == b"\x05\x00"
        writer.write(b"\x05\x01\x00\x01\x7f\x00\x00\x01" + target_port.to_bytes(2, "big"))
        await writer.drain()
        reply = await reader.readexactly(10)
        assert reply[:2] == b"\x05\x00", reply

        async def send():
            for _ in range(chunks):
                writer.write(CHUNK)
                await writer.drain()
            writer.write_eof()
            await writer.drain()

        async def receive():
            for _ in range(chunks):
                assert await reader.readexactly(len(CHUNK)) == CHUNK
            assert await reader.read(1) == b""

        await asyncio.gather(send(), receive())
    finally:
        writer.close()
        await writer.wait_closed()


async def measure(command, flags, paths, port, target, logfile):
    async with running([*command, *flags], logfile) as proc:
        await wait_log(proc, logfile, "Path online ", paths)
        idle = rss_kib(proc.pid)
        peak = idle
        async def sample():
            nonlocal peak
            while True:
                peak = max(peak, rss_kib(proc.pid))
                await asyncio.sleep(0.025)

        sampler = asyncio.create_task(sample())
        chunks = 256
        flows = 8
        try:
            start = time.monotonic()
            async with asyncio.timeout(90):
                await asyncio.gather(*(transfer(port, target, chunks) for _ in range(flows)))
            elapsed = time.monotonic() - start
        finally:
            sampler.cancel()
            await asyncio.gather(sampler, return_exceptions=True)
        return {
            "idle_rss_kib": idle, "peak_rss_kib": peak,
            "elapsed_seconds": round(elapsed, 3),
            "echo_mbps_per_direction": round(flows * chunks * len(CHUNK) * 8 / elapsed / 1e6, 2),
        }


async def verify_masque_fixture(args, root, cert, gateway_port, target_port):
    aether = root / "aether-fixture"
    fixture = args.python_core.resolve().with_name("test_warp_core_fixture.py")
    aether.write_text(f"#!{sys.executable}\n{fixture.read_text()}")
    aether.chmod(0o700)
    peers = root / "masque-peers.txt"
    peers.write_text("162.159.199.230\n2606:4700:103::1\n")
    port = free_port()
    logs = root / "masque.log"
    command = [args.rust_core.resolve(), "client", "--url", f"wss://localhost:{gateway_port}/bond",
               "--ca-file", cert, "--socks-port", port, "--endpoints", peers,
               "--aether-bin", aether, "--aether-state", root / "warp-state",
               "--aether-mode", "masque", "--aether-transport", "h2", "--max-paths", 2]
    async with running(command, logs) as proc:
        await wait_log(proc, logs, "active=2 ipv4=1 ipv6=1 transport=WARP/masque")
        async with asyncio.timeout(30):
            await transfer(port, target_port, 64)

    logs = root / "masque-unavailable.log"
    command[command.index("--aether-bin") + 1] = "/usr/bin/false"
    async with running(command, logs) as proc:
        await wait_log(proc, logs, "Path check failed ", 2)
        reader, writer = await asyncio.open_connection("127.0.0.1", port)
        try:
            writer.write(b"\x05\x01\x00")
            await writer.drain()
            assert await reader.readexactly(2) == b"\x05\x00"
            writer.write(b"\x05\x01\x00\x01\x7f\x00\x00\x01" + target_port.to_bytes(2, "big"))
            await writer.drain()
            assert (await reader.readexactly(10))[:2] == b"\x05\x01"
        finally:
            writer.close()
            await writer.wait_closed()


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--python-core", type=Path, required=True)
    parser.add_argument("--rust-core", type=Path, required=True)
    parser.add_argument("--paths", type=int, default=500, choices=range(1, 501), metavar="1..500")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as name:
        tmp = Path(name)
        cert, key = tmp / "cert.pem", tmp / "key.pem"
        subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                        "-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost",
                        "-keyout", str(key), "-out", str(cert)], check=True, capture_output=True)
        endpoints = tmp / "peers.txt"
        endpoints.write_text("".join(f"127.0.{i // 254}.{i % 254 + 1}\n" for i in range(args.paths)))
        gateway_port, socks_port = free_port(), free_port()
        while socks_port == gateway_port:
            socks_port = free_port()
        echo_server = await asyncio.start_server(echo, "127.0.0.1", 0)
        async with echo_server:
            target = echo_server.sockets[0].getsockname()[1]
            gateway_log = tmp / "gateway.log"
            python = [sys.executable, args.python_core.resolve()]
            gateway = [*python, "gateway", "--bind", "0.0.0.0", "--port", gateway_port,
                       "--cert", cert, "--key", key, "--allow-private-destinations", "--max-paths", args.paths]
            async with running(gateway, gateway_log) as proc:
                await wait_log(proc, gateway_log, "Gateway listening")
                flags = ["client", "--url", f"wss://localhost:{gateway_port}/bond", "--ca-file", cert,
                         "--socks-port", socks_port, "--endpoints", endpoints, "--max-paths", args.paths,
                         "--probe-rate", 50]
                results = {}
                for label, command in (("python", python), ("rust", [args.rust_core.resolve()])):
                    results[label] = await measure(command, flags, args.paths, socks_port, target, tmp / f"{label}.log")
                await verify_masque_fixture(args, tmp, cert, gateway_port, target)
                print(json.dumps({"paths": args.paths, "transport": "loopback TLS WebSocket",
                                  "masque_fixture_dual_stack_and_no_direct_fallback": True,
                                  **results}, indent=2))


if __name__ == "__main__":
    asyncio.run(main())
