"""Bond TCP streams over authenticated WebSocket paths."""
import argparse
import asyncio
import contextlib
import hmac
import ipaddress
import json
import os
import random
import socket
import ssl
import struct
import time
import uuid
from dataclasses import dataclass
from itertools import zip_longest
from pathlib import Path
from urllib.parse import urlsplit

from websockets.asyncio.client import connect
from websockets.asyncio.server import serve
from websockets.exceptions import ConnectionClosed

from aether_transport import lane_dial_options

OPEN, OK, FAIL, DATA, FIN, ACK, RESET = range(7)
HEADER = struct.Struct("!B16sI")
CHUNK = 16 * 1024
WINDOW = 512
SESSION_BUFFER_FRAMES = 4096
RETRY = 1.0
MAX_STREAMS = 256
MAX_SOCKS_CONNECTIONS = MAX_STREAMS + 64
MAX_PENDING_PATHS = 32
SESSION_GRACE = 45
HYBRID_PATH_LIMIT = 700
CDN_PATH_LIMIT = 16
CDN_EDGE_LIST_LIMIT = 32
CDN_HTTPS_PORTS = {443, 2053, 2083, 2087, 2096, 8443}
CLOUDFLARE_EDGE_NETWORKS = tuple(map(ipaddress.ip_network, (
    "103.21.244.0/22", "103.22.200.0/22", "103.31.4.0/22", "104.16.0.0/13",
    "104.24.0.0/14", "108.162.192.0/18", "131.0.72.0/22", "141.101.64.0/18",
    "162.158.0.0/15", "172.64.0.0/13", "173.245.48.0/20", "188.114.96.0/20",
    "190.93.240.0/20", "197.234.240.0/22", "198.41.128.0/17",
    "2400:cb00::/32", "2606:4700::/32", "2803:f800::/32", "2405:b500::/32",
    "2405:8100::/32", "2a06:98c0::/29", "2c0f:f248::/32",
)))


def frame(kind, stream_id, sequence=0, payload=b""):
    return HEADER.pack(kind, stream_id, sequence) + payload


@dataclass(eq=False)
class Lane:
    websocket: object
    latency: float
    sent: int = 0
    family: int = 0

    @property
    def buffered(self):
        return self.websocket.transport.get_write_buffer_size()


class Pool:
    def __init__(self):
        self.lanes = []
        self.positions = {True: 0, False: 0, 4: 0, 6: 0}
        self.families = {4: [], 6: []}
        self.next_family = 4
        self.available = asyncio.Event()
        self.last_online = time.monotonic()
        self.closed = False

    def add(self, lane):
        self.lanes.append(lane)
        if lane.family:
            self.families[lane.family].append(lane)
        self.available.set()

    def remove(self, lane):
        if lane in self.lanes:
            self.lanes.remove(lane)
            if lane.family:
                self.families[lane.family].remove(lane)
        if not self.lanes:
            self.available.clear()
            self.last_online = time.monotonic()

    def choose_lane(self, lanes, position):
        start = self.positions[position] % len(lanes)
        index = start
        lane = lanes[index]
        least_buffered = lane.buffered
        for offset in range(1, len(lanes)):
            if least_buffered < 2 * CHUNK:
                break
            candidate_index = (start + offset) % len(lanes)
            candidate = lanes[candidate_index]
            buffered = candidate.buffered
            if buffered < least_buffered:
                index, lane, least_buffered = candidate_index, candidate, buffered
        return lane, index, least_buffered

    def select_lane(self, is_data):
        if is_data and self.families[4] and self.families[6]:
            family = self.next_family
            lane, index, buffered = self.choose_lane(self.families[family], family)
            if buffered >= 2 * CHUNK:
                other = 10 - family
                candidate, candidate_index, candidate_buffered = self.choose_lane(self.families[other], other)
                if candidate_buffered < buffered:
                    family, lane, index = other, candidate, candidate_index
            self.positions[family] = index + 1
            self.next_family = 10 - family
            return lane
        lane, index, _ = self.choose_lane(self.lanes, is_data)
        self.positions[is_data] = index + 1
        return lane

    async def send(self, message):
        while not self.closed:
            if not self.lanes:
                await asyncio.wait_for(self.available.wait(), SESSION_GRACE)
            if self.closed:
                break
            if not self.lanes:
                continue
            is_data = message[0] == DATA
            lane = self.select_lane(is_data)
            try:
                await lane.websocket.send(message)
                if is_data:
                    lane.sent += len(message) - HEADER.size
                return
            except ConnectionClosed:
                self.remove(lane)
        raise ConnectionError("Tunnel closed")


class Stream:
    def __init__(self, session, stream_id):
        self.session = session
        self.id = stream_id
        self.receive_next = 0
        self.send_next = 0
        self.acked = 0
        self.pending = {}
        self.incoming = {}
        self.received = asyncio.Event()
        self.credit = asyncio.Event()
        self.credit.set()
        self.open_result = asyncio.Event()
        self.ready = False
        self.remote_finished = False
        self.writer = None
        self.task = None

    async def send(self, kind, sequence=0, payload=b""):
        await self.session.pool.send(frame(kind, self.id, sequence, payload))

    async def upload(self, reader):
        while True:
            await self.credit.wait()
            payload = await reader.read(CHUNK)
            await self.session.send_credit.acquire()
            sequence = self.send_next
            self.send_next += 1
            kind = DATA if payload else FIN
            message = frame(kind, self.id, sequence, payload)
            self.pending[sequence] = (message, time.monotonic())
            if len(self.pending) >= WINDOW:
                self.credit.clear()
            await self.session.pool.send(message)
            if kind == FIN:
                return

    async def download(self, writer):
        while not self.remote_finished:
            await self.received.wait()
            while self.receive_next in self.incoming:
                kind, payload, reserved = self.incoming.pop(self.receive_next)
                self.session.reorder_frames -= reserved
                if kind == FIN:
                    writer.write_eof()
                    await writer.drain()
                    self.remote_finished = True
                else:
                    writer.write(payload)
                    await writer.drain()
                self.receive_next += 1
                if self.remote_finished:
                    break
            self.received.clear()
            await self.send(ACK, self.receive_next)

    async def relay(self, reader, writer):
        self.writer = writer
        async with asyncio.TaskGroup() as group:
            group.create_task(self.upload(reader))
            group.create_task(self.download(writer))
        async with asyncio.timeout(SESSION_GRACE):
            while self.pending:
                await asyncio.sleep(0.05)

    def accept(self, kind, sequence, data):
        if kind == ACK:
            if self.acked < sequence <= self.send_next:
                for index in range(self.acked, sequence):
                    if self.pending.pop(index, None) is not None:
                        self.session.send_credit.release()
                self.acked = sequence
                self.credit.set()
        elif kind in (DATA, FIN):
            if not self.remote_finished and self.receive_next <= sequence < self.receive_next + WINDOW:
                reserved = sequence != self.receive_next
                if sequence not in self.incoming and (
                    not reserved or self.session.reorder_frames < SESSION_BUFFER_FRAMES
                ):
                    self.incoming[sequence] = (kind, data, reserved)
                    self.session.reorder_frames += reserved
                    self.received.set()
            elif sequence < self.receive_next:
                self.session.repeat_ack(self)
        elif kind in (OK, FAIL):
            self.ready = kind == OK
            self.open_result.set()
        elif kind == RESET and self.task:
            self.task.cancel()


class Session:
    def __init__(self, gateway=False, allow_private=False):
        self.pool = Pool()
        self.send_credit = asyncio.BoundedSemaphore(SESSION_BUFFER_FRAMES)
        self.reorder_frames = 0
        self.streams = {}
        self.retired = {}
        self.gateway = gateway
        self.allow_private = allow_private
        self.background = set()

    def start(self, coroutine):
        task = asyncio.create_task(coroutine)
        self.background.add(task)
        task.add_done_callback(self.background.discard)
        return task

    def repeat_ack(self, stream):
        async def reply():
            with contextlib.suppress(ConnectionError, TimeoutError):
                await stream.send(ACK, stream.receive_next)
        self.start(reply())

    def retire(self, stream):
        self.streams.pop(stream.id, None)
        self.retired[stream.id] = (time.monotonic(), stream.receive_next)
        for _ in stream.pending:
            self.send_credit.release()
        stream.pending.clear()
        self.reorder_frames -= sum(reserved for _, _, reserved in stream.incoming.values())
        stream.incoming.clear()
        if stream.writer:
            stream.writer.close()

    async def receive(self, websocket):
        async for message in websocket:
            if not isinstance(message, bytes) or len(message) < HEADER.size:
                await websocket.close(code=1002)
                return
            kind, stream_id, sequence = HEADER.unpack_from(message)
            payload = message[HEADER.size:]
            if kind == OPEN and self.gateway and len(payload) <= 512:
                stream = self.streams.get(stream_id)
                if stream is not None:
                    if stream.ready:
                        await stream.send(OK)
                elif stream_id in self.retired or len(self.streams) >= MAX_STREAMS:
                    await self.pool.send(frame(FAIL, stream_id))
                else:
                    stream = Stream(self, stream_id)
                    self.streams[stream_id] = stream
                    stream.task = self.start(self.dial(stream, payload))
            elif stream := self.streams.get(stream_id):
                stream.accept(kind, sequence, payload)
            elif kind in (DATA, FIN) and stream_id in self.retired:
                _, received = self.retired[stream_id]
                await self.pool.send(frame(ACK, stream_id, received))

    async def dial(self, stream, payload):
        try:
            host, port = json.loads(payload)
            if not isinstance(host, str) or type(port) is not int or not 1 <= port <= 65535:
                raise ValueError("Invalid target")
            async with asyncio.timeout(10):
                reader, writer = await open_target(host, port, self.allow_private)
            stream.writer = writer
            stream.ready = True
            await stream.send(OK)
            await stream.relay(reader, writer)
        except (ValueError, TypeError, OSError, TimeoutError, ExceptionGroup):
            with contextlib.suppress(ConnectionError, TimeoutError):
                await stream.send(RESET if stream.ready else FAIL)
        finally:
            self.retire(stream)

    async def maintain(self):
        while True:
            await asyncio.sleep(RETRY / 2)
            now = time.monotonic()
            self.retired = {
                key: value for key, value in self.retired.items() if now - value[0] < 2 * SESSION_GRACE
            }
            if not self.pool.lanes:
                if now - self.pool.last_online > SESSION_GRACE:
                    for stream in list(self.streams.values()):
                        if stream.task:
                            stream.task.cancel()
                continue
            # Alternate streams while retransmitting so one flow can't take the entire pool.
            for stream in list(self.streams.values()):
                expired = [
                    (index, message) for index, (message, sent) in stream.pending.items()
                    if now - sent >= RETRY
                ]
                for index, message in expired[:16]:
                    if index in stream.pending:
                        stream.pending[index] = (message, now)
                        with contextlib.suppress(ConnectionError, TimeoutError):
                            await self.pool.send(message)

    def close(self):
        self.pool.closed = True
        self.pool.available.set()
        for task in list(self.background):
            task.cancel()


async def open_target(host, port, allow_private):
    addresses = await asyncio.get_running_loop().getaddrinfo(host, port, type=socket.SOCK_STREAM)
    for _, _, _, _, endpoint in addresses:
        address = ipaddress.ip_address(endpoint[0].split("%")[0])
        if not allow_private and not address.is_global:
            continue
        try:
            return await asyncio.open_connection(str(address), port)
        except OSError:
            continue
    raise OSError("No reachable permitted destination")


async def socks_client(reader, writer, session):
    stream = None
    try:
        async with asyncio.timeout(15):
            version, count = await reader.readexactly(2)
            if version != 5:
                return
            methods = await reader.readexactly(count)
            writer.write(b"\x05\x00" if 0 in methods else b"\x05\xff")
            await writer.drain()
            if 0 not in methods:
                return
            version, command, reserved, address_type = await reader.readexactly(4)
            if version != 5 or reserved != 0 or command != 1:
                await socks_reply(writer, 7)
                return
            if address_type in (1, 4):
                host = str(ipaddress.ip_address(await reader.readexactly(4 if address_type == 1 else 16)))
            elif address_type == 3:
                size = (await reader.readexactly(1))[0]
                host = (await reader.readexactly(size)).decode("ascii")
            else:
                await socks_reply(writer, 8)
                return
            port = int.from_bytes(await reader.readexactly(2), "big")
            if len(session.streams) >= MAX_STREAMS or not session.pool.lanes:
                await socks_reply(writer, 1)
                return
            stream = Stream(session, uuid.uuid4().bytes)
            stream.writer = writer
            stream.task = asyncio.current_task()
            session.streams[stream.id] = stream
            request = json.dumps([host, port]).encode()
            while not stream.open_result.is_set():
                await stream.send(OPEN, payload=request)
                with contextlib.suppress(TimeoutError):
                    await asyncio.wait_for(stream.open_result.wait(), RETRY)
            await socks_reply(writer, 0 if stream.ready else 5)
        if stream.ready:
            await stream.relay(reader, writer)
    except (OSError, TimeoutError, ValueError, asyncio.IncompleteReadError, ExceptionGroup):
        if stream is not None and session.pool.lanes:
            with contextlib.suppress(ConnectionError, TimeoutError):
                await stream.send(RESET)
    finally:
        if stream is not None:
            session.retire(stream)
        writer.close()


async def socks_reply(writer, code):
    writer.write(bytes((5, code, 0, 1, 0, 0, 0, 0, 0, 0)))
    await writer.drain()


def token():
    secret = os.environ.get("BOND_TOKEN", "")
    if not secret and (directory := os.environ.get("CREDENTIALS_DIRECTORY")):
        secret = (Path(directory) / "bond-token").read_text(encoding="ascii").strip()
    if len(secret) < 32 or not secret.isascii() or any(not c.isalnum() and c not in "-_" for c in secret):
        raise SystemExit("Set BOND_TOKEN to a random URL-safe token of at least 32 characters.")
    return secret


def load_endpoints(filename):
    if not filename:
        return []
    values = []
    for entry in Path(filename).read_text(encoding="utf-8").splitlines():
        entry = entry.split("#", 1)[0].strip()
        if entry:
            values.append(str(ipaddress.ip_address(entry)))
    if len(values) > 10000:
        raise ValueError("Endpoint list cannot exceed 10,000 addresses")
    return list(dict.fromkeys(values))


async def connect_lane(args, authority, address, instance, session, active, selection, tls_context):
    port = authority.port or 443
    warp_mode = args.aether_mode if getattr(args, "aether_bin", None) else None
    cdn = getattr(args, "cdn", False)
    family = ipaddress.ip_address(address).version if warp_mode == "masque" or cdn else 0
    headers = {"Authorization": "Bearer " + args.secret, "X-Bond-Session": instance}
    if family:
        headers["X-Bond-Path-Family"] = str(family)
    async with contextlib.AsyncExitStack() as resources:
        options = await resources.enter_async_context(lane_dial_options(args, address, authority.hostname, port))
        websocket = await resources.enter_async_context(connect(
            args.url,
            additional_headers=headers,
            server_hostname=authority.hostname,
            ssl=tls_context,
            proxy=None,
            open_timeout=6,
            ping_interval=10,
            ping_timeout=6,
            close_timeout=1,
            compression=None,
            max_size=HEADER.size + CHUNK,
            **options,
        ))
        if await asyncio.wait_for(websocket.recv(), 5) != "ready":
            return
        pong = await websocket.ping()
        latency = await asyncio.wait_for(pong, 5)
        async with selection:
            if len(active) >= args.max_paths:
                candidates = active.items()
                missing_family = family and not session.pool.families[family]
                if family and args.max_paths > 1:
                    candidates = [
                        (peer, lane) for peer, lane in candidates
                        if lane.family == family or len(session.pool.families[lane.family]) > 1
                    ]
                worst_address, worst = max(candidates, key=lambda item: item[1].latency)
                if not (missing_family and args.max_paths > 1) and latency >= worst.latency * 0.8:
                    return
                session.pool.remove(worst)
                active.pop(worst_address, None)
                await worst.websocket.close()
            await websocket.send("join")
            if await asyncio.wait_for(websocket.recv(), 5) != "joined":
                return
            lane = Lane(websocket, latency, family=family)
            active[address] = lane
            session.pool.add(lane)
        transport = "CDN/wss" if cdn else f"WARP/{warp_mode}" if warp_mode else "direct"
        def path_counts():
            counts = f"active={len(active)}"
            if family:
                pool = session.pool
                counts += f" ipv4={len(pool.families[4])} ipv6={len(pool.families[6])} total={len(pool.lanes)}"
            return counts

        print(f"Path online {address} RTT={latency*1000:.0f}ms {path_counts()} transport={transport}", flush=True)
        try:
            await session.receive(websocket)
        finally:
            if active.get(address) is lane:
                active.pop(address)
                session.pool.remove(lane)
            print(f"Path offline {address} {path_counts()}", flush=True)


def is_cloudflare_edge(address):
    peer = ipaddress.ip_address(address)
    return any(peer in network for network in CLOUDFLARE_EDGE_NETWORKS)


def cloudflare_edges(resolved):
    addresses = dict.fromkeys(item[4][0] for item in resolved)
    return [address for address in addresses if is_cloudflare_edge(address)]


def custom_cdn_edges(addresses):
    peers = list(dict.fromkeys(str(ipaddress.ip_address(address)) for address in addresses))
    if not peers or len(peers) > CDN_EDGE_LIST_LIMIT:
        raise ValueError(f"Enter between 1 and {CDN_EDGE_LIST_LIMIT} unique CDN IPs.")
    if any(not is_cloudflare_edge(peer) for peer in peers):
        raise ValueError("Use only Cloudflare addresses from its published network ranges.")
    return peers


def sample_cdn_edges():
    rng = random.SystemRandom()
    networks = [network for network in CLOUDFLARE_EDGE_NETWORKS if network.version == 4]
    peers = {"172.67.193.59": None, "104.18.37.228": None}
    while len(peers) < CDN_EDGE_LIST_LIMIT:
        rng.shuffle(networks)
        for network in networks:
            offset = rng.randrange(1, network.num_addresses - 1)
            peers[str(network.network_address + offset)] = None
            if len(peers) == CDN_EDGE_LIST_LIMIT:
                break
    return list(peers)


async def discovery(args, authority, session, instance=None):
    instance = instance or uuid.uuid4().hex
    active = {}
    probes = {}
    selection = asyncio.Lock()
    tls_context = ssl.create_default_context(cafile=args.ca_file)
    while True:
        try:
            addresses = load_endpoints(args.endpoints)
            if getattr(args, "aether_mode", None) == "masque" and getattr(args, "aether_bin", None):
                ipv4 = [address for address in addresses if ":" not in address]
                ipv6 = [address for address in addresses if ":" in address]
                addresses = [address for pair in zip_longest(ipv4, ipv6) for address in pair if address]
            if getattr(args, "cdn", False):
                edge_file = Path(__file__).with_name("cdn-edges.txt")
                try:
                    addresses = custom_cdn_edges(
                        line.partition("#")[0].strip() for line in edge_file.read_text(encoding="ascii").splitlines()
                        if line.partition("#")[0].strip()
                    )
                except FileNotFoundError:
                    resolved = await asyncio.wait_for(asyncio.get_running_loop().getaddrinfo(
                        authority.hostname, authority.port or 443, type=socket.SOCK_STREAM
                    ), timeout=5)
                    addresses = cloudflare_edges(resolved)
                    if not addresses:
                        raise ValueError("CDN hostname did not resolve to a published Cloudflare edge")
            elif not addresses:
                if getattr(args, "aether_bin", None):
                    raise ValueError("WARP mode requires a non-empty list of Cloudflare peers")
                resolved = await asyncio.get_running_loop().getaddrinfo(
                    authority.hostname, authority.port or 443, type=socket.SOCK_STREAM
                )
                addresses = list(dict.fromkeys(item[4][0] for item in resolved))
        except (OSError, ValueError) as error:
            print(f"Endpoint list unavailable: {error}", flush=True)
            await asyncio.sleep(5)
            continue
        selected_addresses = set(addresses)
        for address, task in list(probes.items()):
            if address not in selected_addresses:
                if lane := active.get(address):
                    session.pool.remove(lane)
                task.cancel()
                del probes[address]
        for address in addresses:
            for finished in [key for key, task in probes.items() if task.done()]:
                task = probes.pop(finished)
                if not task.cancelled() and (error := task.exception()) is not None:
                    reason = str(error) or type(error).__name__
                    print(f"Path check failed {finished}: {reason}", flush=True)
            pending_count = len(probes.keys() - active.keys())
            limit = 4 if getattr(args, "cdn", False) else MAX_PENDING_PATHS
            if address not in probes and pending_count < limit:
                probes[address] = session.start(
                    connect_lane(args, authority, address, instance, session, active, selection, tls_context)
                )
            await asyncio.sleep(1 / args.probe_rate)
        await asyncio.sleep(5)


async def gateway(args):
    sessions = {}
    expected = "Bearer " + args.secret

    async def handler(websocket):
        headers = websocket.request.headers
        try:
            provided = headers.get("Authorization", "")
            instance = uuid.UUID(hex=headers.get("X-Bond-Session", "")).hex
        except (ValueError, KeyError):
            await websocket.close(code=1008)
            return
        if websocket.request.path != args.path or not provided.isascii() or not hmac.compare_digest(provided, expected):
            await websocket.close(code=1008)
            return
        family_headers = headers.get_all("X-Bond-Path-Family")
        family = int(family_headers[0]) if family_headers in (["4"], ["6"]) else 0
        try:
            await websocket.send("ready")
            if await asyncio.wait_for(websocket.recv(), 10) != "join":
                return
        except (TimeoutError, ConnectionClosed):
            return
        if instance not in sessions:
            if len(sessions) >= 64:
                await websocket.close(code=1013)
                return
            sessions[instance] = Session(gateway=True, allow_private=args.allow_private_destinations)
            sessions[instance].start(sessions[instance].maintain())
        session = sessions[instance]
        if len(session.pool.lanes) >= args.max_paths:
            await websocket.close(code=1013)
            return
        lane = Lane(websocket, 0, family=family)
        session.pool.add(lane)
        try:
            await websocket.send("joined")
            await session.receive(websocket)
        except ConnectionClosed:
            pass
        finally:
            session.pool.remove(lane)

    tls = None
    if args.cert and args.key:
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.minimum_version = ssl.TLSVersion.TLSv1_2
        tls.load_cert_chain(args.cert, args.key)
    elif args.cert or args.key or args.bind != "127.0.0.1":
        raise SystemExit("Provide both TLS files or bind to 127.0.0.1 behind a TLS reverse proxy.")

    server_options = dict(
        compression=None, max_size=HEADER.size + CHUNK, ping_interval=10, ping_timeout=6,
    )
    async with contextlib.AsyncExitStack() as listeners:
        await listeners.enter_async_context(serve(
            handler, args.bind, args.port, ssl=tls, **server_options,
        ))
        print(f"Gateway listening on {args.bind}:{args.port}", flush=True)
        if getattr(args, "cdn_port", None):
            try:
                cdn_tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
                cdn_tls.minimum_version = ssl.TLSVersion.TLSv1_2
                cdn_tls.load_cert_chain(args.cdn_cert, args.cdn_key)
                await listeners.enter_async_context(serve(
                    handler, "0.0.0.0", args.cdn_port, ssl=cdn_tls, **server_options,
                ))
                print(f"CDN TLS listening on 0.0.0.0:{args.cdn_port}", flush=True)
            except (OSError, ValueError) as error:
                print(f"CDN TLS listener unavailable: {error}", flush=True)
        while True:
            await asyncio.sleep(5)
            for identifier, session in list(sessions.items()):
                if not session.pool.lanes and time.monotonic() - session.pool.last_online > SESSION_GRACE:
                    session.close()
                    del sessions[identifier]


async def client(args):
    authority = urlsplit(args.url)
    if authority.scheme != "wss" or not authority.hostname or authority.username or authority.password:
        raise SystemExit("A wss:// URL with a certificate matching the hostname is required.")
    if args.aether_bin:
        args.aether_bin = str(Path(args.aether_bin).resolve())
        if not os.access(args.aether_bin, os.X_OK) or not args.endpoints or not args.aether_state:
            raise SystemExit("WARP mode requires an Aether binary, --endpoints and --aether-state.")
        if args.aether_port is None:
            args.aether_port = 2408 if args.aether_mode == "wireguard" else 443
    if getattr(args, "cdn_only", False):
        if args.aether_bin or not valid_cdn_url(authority):
            raise SystemExit("CDN-only requires a Cloudflare WSS hostname.")
        args.cdn = True
        args.endpoints = None
        args.max_paths = min(args.max_paths, CDN_PATH_LIMIT)
        args.probe_rate = 1
    session = Session()
    connections = set()

    def accept_socks(reader, writer):
        if len(connections) >= MAX_SOCKS_CONNECTIONS:
            writer.close()
            return
        task = session.start(socks_client(reader, writer, session))
        connections.add(task)
        task.add_done_callback(connections.discard)

    if getattr(args, "cdn_url", None):
        cdn_authority = urlsplit(args.cdn_url)
        cdn_paths = min(CDN_PATH_LIMIT, args.max_paths - 1)
        cdn_args = argparse.Namespace(
            **(vars(args) | {
                "cdn": True, "url": args.cdn_url, "aether_bin": None,
                "endpoints": None, "ca_file": None, "probe_rate": 1,
                "max_paths": cdn_paths,
            })
        )
        args.max_paths -= cdn_paths
        instance = uuid.uuid4().hex
        session.start(discovery(args, authority, session, instance))
        session.start(discovery(cdn_args, cdn_authority, session, instance))
    else:
        session.start(discovery(args, authority, session))
    session.start(session.maintain())
    try:
        async with await asyncio.start_server(
            accept_socks, "127.0.0.1", args.socks_port
        ) as listener:
            print(f"SOCKS5 listening on 127.0.0.1:{args.socks_port}", flush=True)
            await listener.serve_forever()
    finally:
        session.close()


def valid_cdn_url(url):
    if (
        url.scheme != "wss" or not url.hostname or "." not in url.hostname
        or url.username or url.password or (url.port or 443) not in CDN_HTTPS_PORTS
        or url.path != "/bond" or url.query or url.fragment
    ):
        return False
    try:
        ipaddress.ip_address(url.hostname)
    except ValueError:
        return True
    return False


def hybrid_settings(filename, args):
    try:
        settings = json.loads(filename.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return
    if not isinstance(settings, dict):
        raise ValueError("Invalid hybrid settings")
    path_limit = settings.get("path_limit", HYBRID_PATH_LIMIT)
    if type(path_limit) is not int or not 2 <= path_limit <= HYBRID_PATH_LIMIT:
        raise ValueError("Hybrid path limit must be between 2 and 700")
    if args.mode == "client":
        url = urlsplit(settings.get("cdn_url", ""))
        if not valid_cdn_url(url) or not args.aether_bin or args.aether_mode != "masque":
            raise ValueError("Hybrid client requires WARP/MASQUE and a Cloudflare WSS hostname")
        args.cdn_url = url.geturl()
    args.max_paths = path_limit


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    remote = modes.add_parser("gateway")
    remote.add_argument("--bind", default="127.0.0.1")
    remote.add_argument("--port", type=int, default=8443)
    remote.add_argument("--path", default="/bond")
    remote.add_argument("--cert")
    remote.add_argument("--key")
    remote.add_argument("--allow-private-destinations", action="store_true")
    local = modes.add_parser("client")
    local.add_argument("--url", required=True)
    local.add_argument("--socks-port", type=int, default=1080)
    local.add_argument("--endpoints")
    local.add_argument("--ca-file")
    local.add_argument("--aether-bin")
    local.add_argument("--aether-state")
    local.add_argument("--aether-mode", choices=["masque", "wireguard"], default="masque")
    local.add_argument("--cdn-only", action="store_true")
    local.add_argument("--aether-port", type=int, choices=range(1, 65536), metavar="1..65535")
    local.add_argument("--aether-transport", choices=["h2", "h3"], default="h2")
    local.add_argument("--probe-rate", type=int, default=10, choices=range(1, 51), metavar="1..50")
    for mode in (remote, local):
        mode.add_argument("--max-paths", type=int, default=8, choices=range(1, HYBRID_PATH_LIMIT + 1), metavar="1..700")
    args = parser.parse_args()
    try:
        hybrid_settings(Path(__file__).with_name("hybrid.json"), args)
    except (OSError, ValueError, TypeError) as error:
        raise SystemExit(f"Hybrid configuration error: {error}") from error
    if args.mode == "gateway":
        cdn_port_file = Path(__file__).with_name("cdn-port")
        if cdn_port_file.exists():
            try:
                port = int(cdn_port_file.read_text(encoding="ascii"))
                credentials = Path(os.environ["CREDENTIALS_DIRECTORY"])
                if port not in CDN_HTTPS_PORTS or port == args.port:
                    raise ValueError("Choose a supported CDN HTTPS port separate from the gateway port.")
                args.cdn_port = port
                args.cdn_cert = credentials / "cdn-cert"
                args.cdn_key = credentials / "cdn-key"
            except (OSError, KeyError, ValueError) as error:
                print(f"CDN TLS listener configuration unavailable: {error}", flush=True)
    args.secret = token()
    with contextlib.suppress(KeyboardInterrupt):
        asyncio.run(gateway(args) if args.mode == "gateway" else client(args))


if __name__ == "__main__":
    main()

