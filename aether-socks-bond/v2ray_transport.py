"""Carry authenticated Bond paths through a local Xray VLESS client."""

import asyncio
import contextlib
import ipaddress
import json
import re
import socket
import tempfile
import uuid
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

from aether_transport import open_socks_socket

EDGE_LIMIT = 32
CLOUDFLARE_EDGE_NETWORKS = tuple(map(ipaddress.ip_network, (
    "103.21.244.0/22", "103.22.200.0/22", "103.31.4.0/22", "104.16.0.0/13",
    "104.24.0.0/14", "108.162.192.0/18", "131.0.72.0/22", "141.101.64.0/18",
    "162.158.0.0/15", "172.64.0.0/13", "173.245.48.0/20", "188.114.96.0/20",
    "190.93.240.0/20", "197.234.240.0/22", "198.41.128.0/17",
    "2400:cb00::/32", "2606:4700::/32", "2803:f800::/32", "2405:b500::/32",
    "2405:8100::/32", "2a06:98c0::/29", "2c0f:f248::/32",
)))


@dataclass(frozen=True)
class Profile:
    uuid: str
    address: str
    port: int
    sni: str
    host: str
    path: str
    fingerprint: str | None
    cipher_suites: str | None
    finalmask: dict | None


def parse_fragment(value):
    def valid_range(piece, maximum, minimum=0):
        if not isinstance(piece, str) or not re.fullmatch(r"[0-9]{1,5}(?:-[0-9]{1,5})?", piece):
            return False
        low, _, high = piece.partition("-")
        return minimum <= int(low) <= int(high or low) <= maximum

    mask = json.loads(value)
    if not isinstance(mask, dict) or set(mask) != {"tcp"}:
        raise ValueError
    layers = mask["tcp"]
    if not isinstance(layers, list) or not 1 <= len(layers) <= 4:
        raise ValueError
    for layer in layers:
        if not isinstance(layer, dict) or set(layer) != {"type", "settings"} or layer["type"] != "fragment":
            raise ValueError
        settings = layer["settings"]
        if not isinstance(settings, dict) or set(settings) != {"packets", "lengths", "delays", "maxSplit"}:
            raise ValueError
        if settings["packets"] != "tlshello" and not valid_range(settings["packets"], 32, 1):
            raise ValueError
        for field, minimum, maximum in (("lengths", 1, 16384), ("delays", 0, 10)):
            values = settings[field]
            if not isinstance(values, list) or not 1 <= len(values) <= 16:
                raise ValueError
            if not all(valid_range(item, maximum, minimum) for item in values):
                raise ValueError
        if not valid_range(settings["maxSplit"], 1024):
            raise ValueError
    return mask


def parse_link(link):
    message = "Enter a VLESS link with WebSocket and TLS, without an insecure TLS override."
    try:
        if not 0 < len(link) <= 8192 or any(char.isspace() for char in link):
            raise ValueError
        url = urlsplit(link)
        options = parse_qs(url.query, max_num_fields=32)
        address = url.hostname
        port = url.port or 443
        identity = str(uuid.UUID(url.username or ""))
        if (
            url.scheme != "vless" or not address or url.password or url.path
            or options.get("security") != ["tls"] or options.get("type") != ["ws"]
            or options.get("encryption", ["none"]) != ["none"]
            or options.get("flow") or options.get("allowInsecure", ["0"]) != ["0"]
            or options.get("insecure", ["0"]) != ["0"]
            or port not in {443, 2053, 2083, 2087, 2096, 8443}
        ):
            raise ValueError
        host = options.get("host", [address])[0]
        sni = options.get("sni", [host])[0]
        path = options.get("path", ["/"])[0]
        if (
            not all(re.fullmatch(r"[A-Za-z0-9.-]+", name) and "." in name for name in (host, sni))
            or not re.fullmatch(r"[A-Za-z0-9.:-]+", address)
            or not path.startswith("/") or any(ord(char) < 32 or ord(char) == 127 for char in path)
        ):
            raise ValueError
    except (TypeError, ValueError):
        raise ValueError(message) from None
    try:
        if any(len(options.get(key, [])) > 1 for key in ("fp", "cs", "fm")):
            raise ValueError
        fingerprint = options.get("fp", [None])[0]
        if fingerprint is not None and not re.fullmatch(r"[A-Za-z0-9_]{1,80}", fingerprint):
            raise ValueError
        ciphers = options.get("cs", [None])[0]
        if ciphers is not None and not re.fullmatch(r"TLS_[A-Z0-9_]+(?::TLS_[A-Z0-9_]+){0,31}", ciphers):
            raise ValueError
        mask = parse_fragment(options["fm"][0]) if "fm" in options else None
    except (TypeError, ValueError, RecursionError):
        raise ValueError("Invalid PattNG TLS or TCP fragment settings.") from None
    return Profile(identity, address, port, sni, host, path, fingerprint, ciphers, mask)


def validate_edges(values):
    edges = {}
    for value in values:
        ip = ipaddress.ip_address(value)
        if ip.version == 6 and ip.scope_id:
            raise ValueError("Scoped IPv6 addresses cannot be used.")
        if not any(ip in network for network in CLOUDFLARE_EDGE_NETWORKS):
            raise ValueError("Use only IPv4 or IPv6 addresses in published Cloudflare ranges.")
        edges[str(ip)] = None
    if not 1 <= len(edges) <= EDGE_LIMIT:
        raise ValueError(f"Enter between 1 and {EDGE_LIMIT} Cloudflare IPs.")
    return list(edges)


async def edge_candidates(profile, filename):
    try:
        return validate_edges(filename.read_text(encoding="ascii").split())
    except FileNotFoundError:
        pass
    found = await asyncio.wait_for(asyncio.get_running_loop().getaddrinfo(
        profile.address, profile.port, type=socket.SOCK_STREAM
    ), timeout=5)
    ips = (ipaddress.ip_address(row[4][0]) for row in found)
    edges = list(dict.fromkeys(str(ip) for ip in ips if any(
        ip in network for network in CLOUDFLARE_EDGE_NETWORKS
    )))
    if not edges:
        raise ValueError("The V2Ray endpoint has no eligible Cloudflare addresses.")
    return edges[:EDGE_LIMIT]


def xray_config(profile, peer, local_port):
    tls = {"serverName": profile.sni, "alpn": ["http/1.1"], "allowInsecure": False}
    if profile.fingerprint:
        tls["fingerprint"] = profile.fingerprint
    if profile.cipher_suites:
        tls["cipherSuites"] = profile.cipher_suites
    stream = {
        "network": "ws", "security": "tls", "tlsSettings": tls,
        "wsSettings": {"host": profile.host, "path": profile.path},
    }
    if profile.finalmask:
        stream["finalmask"] = profile.finalmask
    return {
        "log": {"loglevel": "none"},
        "inbounds": [{
            "listen": "127.0.0.1", "port": local_port,
            "protocol": "socks", "settings": {"auth": "noauth", "udp": False},
        }],
        "outbounds": [{
            "protocol": "vless",
            "settings": {"vnext": [{
                "address": peer, "port": profile.port,
                "users": [{"id": profile.uuid, "encryption": "none"}],
            }]},
            "streamSettings": stream,
        }],
    }


@contextlib.asynccontextmanager
async def v2ray_socket(args, peer, host, port):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        local_port = listener.getsockname()[1]
    with tempfile.TemporaryDirectory(dir=args.aether_state, prefix="xray-") as directory:
        config = Path(directory) / "client.json"
        config.write_text(json.dumps(xray_config(args.v2ray, peer, local_port)), encoding="utf-8")
        process = await asyncio.create_subprocess_exec(
            args.v2ray_binary, "run", "-c", str(config),
            stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL,
        )
        connection = None
        try:
            async with asyncio.timeout(12):
                while process.returncode is None:
                    try:
                        connection = await open_socks_socket(local_port, host, port)
                        break
                    except ConnectionRefusedError:
                        await asyncio.sleep(0.1)
            if connection is None:
                raise OSError("Xray exited before making a SOCKS connection.")
            yield connection
        finally:
            if connection is not None:
                connection.close()
            if process.returncode is None:
                with contextlib.suppress(ProcessLookupError):
                    process.terminate()
                try:
                    await asyncio.wait_for(process.wait(), 3)
                except TimeoutError:
                    with contextlib.suppress(ProcessLookupError):
                        process.kill()
                    await process.wait()
