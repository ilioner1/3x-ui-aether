import argparse
import asyncio
import contextlib
import datetime
import json
import os
from pathlib import Path
import socket
import ssl
import tempfile
import uuid
from urllib.parse import urlencode, urlsplit
from unittest.mock import patch

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import rsa
from cryptography.x509.oid import NameOID

import bond
from v2ray_transport import parse_link, validate_edges, xray_config


PROFILE = "vless://11111111-2222-4333-8444-555555555555@edge.example:2053?security=tls&type=ws&sni=tls.example&host=web.example&path=%2Fstream"


def certificates(path):
    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "localhost")])
    now = datetime.datetime.now(datetime.timezone.utc)
    cert = (
        x509.CertificateBuilder().subject_name(name).issuer_name(name)
        .public_key(key.public_key()).serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(days=1))
        .not_valid_after(now + datetime.timedelta(days=1))
        .add_extension(x509.SubjectAlternativeName([x509.DNSName("localhost")]), critical=False)
        .sign(key, hashes.SHA256())
    )
    certfile = path / "cert.pem"
    keyfile = path / "key.pem"
    certfile.write_bytes(cert.public_bytes(serialization.Encoding.PEM))
    keyfile.write_bytes(key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
    return str(certfile), str(keyfile)


async def echo(reader, writer):
    while data := await reader.read(8192):
        writer.write(data)
        await writer.drain()
    writer.close()
    await writer.wait_closed()


async def wait_for(predicate):
    async with asyncio.timeout(9):
        while not predicate():
            await asyncio.sleep(0.02)


async def verify_500_paths():
    class RecordingSocket:
        def __init__(self):
            self.transport = self
            self.buffered = 0
            self.frames = []

        def get_write_buffer_size(self):
            return self.buffered

        async def send(self, message):
            self.frames.append(message)

    session = bond.Session()
    session.pool.positions[True] = 0
    lanes = [bond.Lane(RecordingSocket(), 0.01) for _ in range(500)]
    for lane in lanes:
        session.pool.add(lane)
    stream = bond.Stream(session, bytes(16))
    reader = asyncio.StreamReader()
    lanes[0].latency = 0.001
    reader.feed_data(b"x" * bond.CHUNK * (len(lanes) + bond.STARTUP_FRAMES))
    reader.feed_eof()
    await asyncio.wait_for(stream.upload(reader), 5)
    first_frames = lanes[0].websocket.frames[:bond.STARTUP_FRAMES]
    assert [bond.HEADER.unpack_from(message)[2] for message in first_frames] == list(range(bond.STARTUP_FRAMES))
    assert all(lane.sent >= bond.CHUNK for lane in lanes)
    frames_sent = 501 + bond.STARTUP_FRAMES
    assert len(stream.pending) == frames_sent
    stream.accept(bond.ACK, frames_sent, b"")
    assert not stream.pending

    lanes[0].websocket.buffered = 2 * bond.CHUNK
    session.pool.positions[True] = 0
    await stream.send(bond.DATA, frames_sent, b"ready")
    assert lanes[0].sent == (bond.STARTUP_FRAMES + 1) * bond.CHUNK
    assert lanes[1].sent == bond.CHUNK + len(b"ready")
    print("PASS: one upload carried data across all 500 simulated paths")

    dual_stack = bond.Pool()
    ipv4 = [bond.Lane(RecordingSocket(), 0.01, family=4) for _ in range(3)]
    ipv6 = bond.Lane(RecordingSocket(), 0.01, family=6)
    for lane in [*ipv4, ipv6]:
        dual_stack.add(lane)
    for sequence in range(bond.STARTUP_FRAMES, bond.STARTUP_FRAMES + 6):
        await dual_stack.send(bond.frame(bond.DATA, stream.id, sequence, b"x"))
    assert [lane.sent for lane in ipv4] == [1, 1, 1]
    assert ipv6.sent == 3
    ipv6.websocket.buffered = 2 * bond.CHUNK
    for sequence in range(bond.STARTUP_FRAMES + 6, bond.STARTUP_FRAMES + 10):
        await dual_stack.send(bond.frame(bond.DATA, stream.id, sequence, b"x"))
    assert sum(lane.sent for lane in ipv4) == 7
    assert ipv6.sent == 3
    ipv6.websocket.buffered = 0
    await dual_stack.send(bond.frame(bond.DATA, stream.id, bond.STARTUP_FRAMES + 10, b"x"))
    assert ipv6.sent == 4
    dual_stack.remove(ipv6)
    await dual_stack.send(bond.frame(bond.DATA, stream.id, bond.STARTUP_FRAMES + 11, b"x"))
    assert sum(lane.sent for lane in ipv4) == 8
    print("PASS: MASQUE data alternates IP families and skips a backed-up family")

async def verify_socks_connection_limit():
    args = argparse.Namespace(url="wss://localhost/bond", aether_bin=None, socks_port=0)
    listener = asyncio.get_running_loop().create_future()
    start_server = asyncio.start_server

    async def capture_listener(*args, **kwargs):
        server = await start_server(*args, **kwargs)
        listener.set_result(server.sockets[0].getsockname())
        return server

    with patch.object(bond, "MAX_SOCKS_CONNECTIONS", 2), patch.object(
        bond, "discovery", return_value=None
    ), patch.object(asyncio, "start_server", side_effect=capture_listener):
        task = asyncio.create_task(bond.client(args))
        try:
            address = await asyncio.wait_for(listener, 5)
            writers = []
            try:
                for _ in range(2):
                    reader, writer = await asyncio.open_connection(*address)
                    writers.append(writer)
                    writer.write(b"\x05\x01\x00")
                    assert await asyncio.wait_for(reader.readexactly(2), 5) == b"\x05\x00"
                reader, writer = await asyncio.open_connection(*address)
                writers.append(writer)
                assert await asyncio.wait_for(reader.read(1), 5) == b""
            finally:
                for writer in writers:
                    writer.close()
                    await writer.wait_closed()
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)
    print("PASS: newly accepted SOCKS connections are capped before their handshake")


async def verify_hybrid():
    profile = parse_link(PROFILE)
    config = xray_config(profile, "104.18.37.228", 1089)["outbounds"][0]
    assert config["settings"]["vnext"][0]["address"] == "104.18.37.228"
    assert config["streamSettings"]["tlsSettings"]["serverName"] == "tls.example"
    assert config["streamSettings"]["wsSettings"] == {"host": "web.example", "path": "/stream"}
    mask = {"tcp": [
        {"type": "fragment", "settings": {
            "packets": "tlshello", "lengths": ["5", "94", "1"], "delays": ["0"], "maxSplit": "0",
        }},
        {"type": "fragment", "settings": {
            "packets": "1-1", "lengths": ["109", "1"], "delays": ["1"], "maxSplit": "355",
        }},
    ]}
    optimized = parse_link(PROFILE + "&" + urlencode({
        "fp": "unsafe", "cs": "TLS_AES_256_GCM_SHA384:TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
        "fm": json.dumps(mask), "insecure": "0",
    }))
    stream = xray_config(optimized, "104.18.37.228", 1089)["outbounds"][0]["streamSettings"]
    assert stream["finalmask"] == mask
    assert stream["tlsSettings"]["fingerprint"] == "unsafe"
    assert stream["tlsSettings"]["cipherSuites"] == optimized.cipher_suites
    assert stream["tlsSettings"]["allowInsecure"] is False
    assert validate_edges(["104.18.37.228", "2606:4700::1", "104.18.37.228"]) == ["104.18.37.228", "2606:4700::1"]
    for validate, value in ((validate_edges, ["127.0.0.1"]), (parse_link, PROFILE.replace("type=ws", "type=grpc")),
                            (parse_link, PROFILE + "&allowInsecure=1"),
                            (parse_link, PROFILE + "&insecure=1"),
                            (parse_link, PROFILE + "&" + urlencode({"fm": '{"udp":[]}' } ))):
        try:
            validate(value)
        except ValueError:
            pass
        else:
            raise AssertionError("Invalid V2Ray settings were accepted")
    with tempfile.TemporaryDirectory() as temporary:
        binary = Path(temporary) / "aether"
        binary.touch()
        settings = Path(temporary) / "hybrid.json"
        settings.write_text(json.dumps({
            "cdn_url": "wss://tun.example.com:8443/bond", "path_limit": 700
        }), encoding="utf-8")
        args = argparse.Namespace(
            mode="client", url="wss://213.189.26.86/bond", max_paths=500,
            aether_bin=str(binary), aether_mode="masque", aether_state=temporary,
            aether_port=None, endpoints="peers.txt", socks_port=0,
        )
        with patch.dict(os.environ, {"CREDENTIALS_DIRECTORY": temporary}):
            bond.hybrid_settings(settings, args)
            assert not hasattr(args, "v2ray")
            (Path(temporary) / "v2ray-profile").write_text(PROFILE, encoding="utf-8")
            with patch.object(bond.os, "access", return_value=True):
                bond.hybrid_settings(settings, args)
        with patch.object(bond.os, "access", return_value=True), patch.object(
            bond, "discovery", return_value=None
        ) as discover:
            task = asyncio.create_task(bond.client(args))
            try:
                await wait_for(lambda: discover.await_count == 2)
                v2ray, masque = (call.args for call in discover.await_args_list)
                assert masque[2] is v2ray[2] and masque[3] == v2ray[3]
                assert masque[0].aether_bin and v2ray[0].aether_bin is None
                assert v2ray[0].v2ray == profile and masque[0].v2ray is None
                assert v2ray[0].max_paths == 16 and masque[0].max_paths + v2ray[0].max_paths == 500
                assert v2ray[1] == masque[1]
            finally:
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)
    print("PASS: V2Ray and MASQUE use one authenticated gateway and one session")


async def verify():
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        cert, key = certificates(directory)
        endpoints = directory / "peers.txt"
        endpoints.write_text("127.0.0.1\n127.0.0.2\n127.0.0.2\n", encoding="utf-8")
        assert bond.load_endpoints(endpoints) == ["127.0.0.1", "127.0.0.2"]
        endpoints.write_text("127.0.0.1\n", encoding="utf-8")
        with socket.socket() as probe:
            probe.bind(("0.0.0.0", 0))
            port = probe.getsockname()[1]
        args = argparse.Namespace(bind="0.0.0.0", port=port, path="/bond", cert=cert,
                                  key=key, max_paths=2, allow_private_destinations=True,
                                  url=f"wss://localhost:{port}/bond", ca_file=cert,
                                  endpoints=str(endpoints), probe_rate=20, secret="example_" * 8)
        session = bond.Session()
        gateway = asyncio.create_task(bond.gateway(args))
        jobs = [session.start(session.maintain())]
        instance = uuid.uuid4().hex
        extra = argparse.Namespace(**(vars(args) | {"v2ray": parse_link(PROFILE), "endpoints": None}))

        @contextlib.asynccontextmanager
        async def proxy_socket(path_args, peer, host, port):
            assert path_args.v2ray and peer == "104.18.37.228" and host == "localhost"
            with socket.socket() as connection:
                connection.setblocking(False)
                await asyncio.get_running_loop().sock_connect(connection, ("127.0.0.1", port))
                yield connection

        patches = (
            patch.object(bond, "edge_candidates", return_value=["104.18.37.228"]),
            patch.object(bond, "v2ray_socket", new=proxy_socket),
        )
        for override in patches:
            override.start()
        for path_args in (args, extra):
            jobs.append(session.start(bond.discovery(path_args, urlsplit(path_args.url), session, instance)))
        try:
            await wait_for(lambda: len(session.pool.lanes) == 2)
            async with bond.connect(args.url, ssl=ssl.create_default_context(cafile=cert), proxy=None) as denied:
                try:
                    await denied.recv()
                except bond.ConnectionClosed as error:
                    assert error.rcvd.code == 1008
                else:
                    raise AssertionError("Unauthenticated path was accepted")
            async with await asyncio.start_server(echo, "127.0.0.1", 0) as target:
                async with await asyncio.start_server(lambda r,w: bond.socks_client(r,w,session), "127.0.0.1", 0) as socks:
                    reader, writer = await asyncio.open_connection("127.0.0.1", socks.sockets[0].getsockname()[1])
                    writer.write(b"\x05\x01\x00")
                    await writer.drain()
                    assert await reader.readexactly(2) == b"\x05\x00"
                    writer.write(b"\x05\x01\x00\x01\x7f\x00\x00\x01" + target.sockets[0].getsockname()[1].to_bytes(2,"big"))
                    await writer.drain()
                    assert (await reader.readexactly(10))[1] == 0
                    lane1, lane2 = session.pool.lanes
                    data = os.urandom(12 * 1024 * 1024)
                    writer.write(data)
                    await writer.drain()
                    assert await asyncio.wait_for(reader.readexactly(len(data)), 10) == data
                    assert lane1.sent > 0 and lane2.sent > 0
                    data = os.urandom(280000)
                    writer.write(data)
                    await lane1.websocket.close()
                    await wait_for(lambda: len(session.pool.lanes) == 1)
                    await writer.drain()
                    assert await asyncio.wait_for(reader.readexactly(len(data)), 10) == data
                    writer.write_eof()
                    await writer.drain()
                    assert await asyncio.wait_for(reader.read(), 10) == b""
                    writer.close()
                    await writer.wait_closed()
            async with await asyncio.start_server(echo, "127.0.0.1", 0) as private_target:
                with contextlib.suppress(OSError):
                    _, socket_writer = await bond.open_target("127.0.0.1", private_target.sockets[0].getsockname()[1], False)
                    socket_writer.close()
                    raise AssertionError("Private destination accepted")
            print("PASS: verified mixed WebSocket paths, ordered SOCKS traffic, and failover")
        finally:
            session.close()
            gateway.cancel()
            await asyncio.gather(gateway, *jobs, return_exceptions=True)
            for override in patches:
                override.stop()


if __name__ == "__main__":
    asyncio.run(verify_500_paths())
    asyncio.run(verify_socks_connection_limit())
    asyncio.run(verify_hybrid())
    asyncio.run(verify())
