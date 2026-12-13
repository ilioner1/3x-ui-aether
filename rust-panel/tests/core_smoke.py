"""Local data-plane compatibility and fail-closed checks."""
import concurrent.futures
import contextlib
import hashlib
import ssl
import os
import json
import pathlib
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import uuid
import time
socketserver.ThreadingTCPServer.request_queue_size=128
from runtime_smoke import available_port, wait_ready

HOST = "127.0.0.1"
USER = uuid.uuid4()
PASSWORD = uuid.uuid4().hex


class Echo(socketserver.BaseRequestHandler):
    def handle(self):
        self.server.contacted.set()
        while data := self.request.recv(4096):
            self.request.sendall(data)


@contextlib.contextmanager
def running(binary, config, root):
    path = root / (binary.name + ".json")
    path.write_text(json.dumps(config))
    subprocess.run([binary, "run", "-test", "-c", path], check=True, timeout=10)
    with subprocess.Popen([binary, "run", "-c", path]) as proc:
        try:
            with wait_ready(proc, config["inbounds"][0]["port"]):
                yield proc
        finally:
            proc.terminate()
            proc.wait(timeout=5)


def transfer(port, header, reply, payload):
    with socket.create_connection((HOST, port), timeout=5) as client:
        client.sendall(header + payload)
        with client.makefile("rb") as reader:
            assert reader.read(len(reply)) == reply
            assert reader.read(len(payload)) == payload


def rejected(port, header):
    with socket.create_connection((HOST, port), timeout=3) as client:
        client.sendall(header + b"forbidden")
        try:
            assert client.recv(1) == b""
        except ConnectionResetError:
            pass


class SocksMarker(socketserver.StreamRequestHandler):
    def handle(self):
        self.request.settimeout(3)
        assert self.rfile.read(3) == b"\5\1\0"
        self.request.sendall(b"\5\0")
        assert self.rfile.read(4) == b"\5\1\0\3"
        assert self.rfile.read(self.rfile.read(1)[0]) == b"test.invalid"
        assert self.rfile.read(2) == b"\1\xbb"
        self.request.sendall(b"\5\0\0\1" + bytes(6))
        self.request.sendall(self.server.marker + self.rfile.read(4))


def many_routes(root, core):
    config = {"inbounds": [], "outbounds": [{"tag": "deny", "protocol": "blackhole"}],
              "routing": {"rules": []}}
    with contextlib.ExitStack() as stack:
        for index in range(24):
            proxy = stack.enter_context(socketserver.ThreadingTCPServer((HOST, 0), SocksMarker))
            proxy.marker = bytes([index])
            threading.Thread(target=proxy.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True).start()
            stack.callback(proxy.shutdown)
            config["outbounds"].append(dict(tag=f"bridge-{index}", protocol="socks",
                                            settings={"servers": [{"address": HOST, "port": proxy.server_address[1]}]}))
        ports = set()
        while len(ports) < 24:
            ports.add(available_port())
        for index, port in enumerate(sorted(ports)):
            config["inbounds"].append(dict(tag=f"in-{index}", protocol="http", listen=HOST, port=port, settings={}))
            config["routing"]["rules"].append(dict(type="field", inboundTag=[f"in-{index}"],
                                                    outboundTag=f"bridge-{index}"))
        def visit(index):
            port = config["inbounds"][index]["port"]
            with socket.create_connection((HOST, port), timeout=5) as sock, sock.makefile("rb") as reader:
                sock.sendall(b"CONNECT test.invalid:443 HTTP/1.1\r\n\r\nping")
                assert reader.readline().startswith(b"HTTP/1.1 200")
                assert reader.readline() == b"\r\n"
                assert reader.read(5) == bytes([index]) + b"ping"
        with running(core, config, root), concurrent.futures.ThreadPoolExecutor(24) as pool:
            list(pool.map(visit, list(range(24)) * 3))
    print("PASS 72 requests across 24 independently identified local SOCKS exits")


def udp_proxy_check(core,config,root,port):
    import copy
    cfg=copy.deepcopy(config)
    with socket.socket() as listener, socket.socket(socket.AF_INET,socket.SOCK_DGRAM) as peer:
        listener.bind((HOST,0))
        listener.listen()
        listener.settimeout(5)
        peer.bind((HOST,0))
        peer.settimeout(5)
        cfg["outbounds"]=[{"protocol":"socks","tag":"proxy","settings":{"servers":[{"address":HOST,"port":listener.getsockname()[1]}]}}]
        for mux in (False,True):
            with running(core,cfg,root),socket.create_connection((HOST,port),timeout=5) as c:
                ip=socket.inet_aton("192.0.2.12")
                address=b"\x01\xbb\x01"+ip
                if mux:
                    c.sendall(b"\0"+USER.bytes+b"\0\3"+b"\0\x0c\0\1\1\1\2"+address+b"\0\4test")
                else:
                    c.sendall(b"\0"+USER.bytes+b"\0\2"+address)
                with listener.accept()[0] as proxy,proxy.makefile("rb") as reader,c.makefile("rb") as incoming:
                    proxy.settimeout(5)
                    assert reader.read(3)==bytes([5,1,0])
                    proxy.sendall(bytes([5,0]))
                    assert reader.read(10)==bytes([5,3,0,1])+bytes(6)
                    proxy.sendall(bytes([5,0,0,1])+socket.inet_aton(HOST)+struct.pack("!H",peer.getsockname()[1]))
                    assert incoming.read(2)==bytes(2)
                    if not mux: c.sendall(b"\0\x04test")
                    msg,addr=peer.recvfrom(100)
                    assert msg==bytes([0,0,0,1])+ip+b"\x01\xbbtest"
                    peer.sendto(msg[:2]+b"\x01"+msg[3:-4]+b"fake",addr)
                    peer.sendto(msg[:-4]+b"back",addr)
                    if mux: assert incoming.read(14)==b"\0\x0c\0\1\2\1\2"+address
                    assert incoming.read(6)==b"\0\x04back"
    print("PASS VLESS UDP and XUDP -> SOCKS5 UDP association, destination and fragment checks",flush=True)


def split_order(port, head):
    import http.client
    def post(path, data, expected=200):
        conn=http.client.HTTPConnection(HOST,port,timeout=4)
        try:
            conn.request("POST","/stream/"+path,data)
            res=conn.getresponse()
            assert res.status==expected, res.status
            res.read()
        finally:
            conn.close()
    post("test/invalid",b"bad",400)
    post("test/1",b"second")
    post("test/1",b"second")
    post("test/0",head+b"first")
    conn=http.client.HTTPConnection(HOST,port,timeout=4)
    try:
        conn.request("GET","/stream/test")
        res=conn.getresponse()
        assert res.status==200
        assert res.read(13)==bytes(2)+b"firstsecond"
        post("test/2",b"end")
        assert res.read(3)==b"end"
    finally:
        conn.close()
    print("PASS XHTTP out-of-order, duplicate and invalid sequence",flush=True)


def check(root, echo, core, xray):
    ports = set()
    while len(ports) < 5:
        ports.add(available_port())
    vless, trojan, mixed, local, dead = ports
    target = echo.server_address[1]
    dest = b"\x01" + socket.inet_aton(HOST) + struct.pack("!H", target)
    vhead = b"\0" + USER.bytes + b"\0\1" + dest[-2:] + dest[:-2]
    thead = hashlib.sha224(PASSWORD.encode()).hexdigest().encode() + b"\r\n\1" + dest + b"\r\n"
    http = f"CONNECT {HOST}:{target} HTTP/1.1\r\nHost: localhost\r\n\r\n".encode()
    inbound = lambda name, port, settings: dict(tag=name, listen=HOST, port=port, protocol=name, settings=settings)
    config = {
        "inbounds": [
            inbound("vless", vless, {"clients": [{"id": str(USER)}], "decryption": "none"}),
            inbound("trojan", trojan, {"clients": [{"password": PASSWORD}]}),
            inbound("mixed", mixed, {}),
        ],
        "outbounds": [{"tag": "direct", "protocol": "freedom"}],
    }
    payload = bytes(range(256)) * 512
    with running(core, config, root) as proc:
        rejected(vless, b"\0" + uuid.uuid4().bytes + vhead[17:])
        rejected(trojan, b"0" * 56 + thead[56:])
        assert not echo.contacted.is_set()
        transfer(vless, vhead, b"\0\0", payload)
        with socket.socket(socket.AF_INET,socket.SOCK_DGRAM) as peer, socket.create_connection((HOST,vless),timeout=5) as c:
            peer.bind((HOST,0))
            peer.settimeout(3)
            c.sendall(b"\0"+USER.bytes+b"\0\2"+struct.pack("!H",peer.getsockname()[1])+dest[:-2])
            with c.makefile("rb") as f:
                assert f.read(2)==bytes(2)
                for packet in (b"udp",bytes(range(256))*5):
                    c.sendall(struct.pack("!H",len(packet))+packet)
                    msg,addr=peer.recvfrom(65536)
                    assert msg==packet
                    peer.sendto(msg[::-1],addr)
                    assert f.read(2)==struct.pack("!H",len(msg)) and f.read(len(msg))==msg[::-1]
        with socket.socket(socket.AF_INET,socket.SOCK_DGRAM) as a, socket.socket(socket.AF_INET,socket.SOCK_DGRAM) as b, socket.create_connection((HOST,vless),timeout=5) as c:
            for peer in (a,b):
                peer.bind((HOST,0))
                peer.settimeout(3)
            c.sendall(b"\0"+USER.bytes+b"\0\3")
            with c.makefile("rb") as f:
                assert f.read(2)==bytes(2)
                for sid,status,peer,explicit in [(0,1,a,True),(1,1,b,True),(0,2,b,True),(0,2,a,False)]:
                    addr=struct.pack("!H",peer.getsockname()[1])+dest[:-2]
                    meta=struct.pack("!HBB",sid,status,1)+(b"\2"+addr if explicit else b"")+(bytes(8) if status==1 else b"")
                    msg=os.urandom(1200)
                    c.sendall(struct.pack("!H",len(meta))+meta+struct.pack("!H",len(msg))+msg)
                    packet,source=peer.recvfrom(65536)
                    assert packet==msg
                    peer.sendto(packet[::-1],source)
                    head=struct.pack("!HHBBB",len(addr)+5,sid,2,1,2)+addr+struct.pack("!H",len(msg))
                    assert f.read(len(head))==head and f.read(len(msg))==msg[::-1]
        print("PASS XUDP two sessions, per-packet target and implicit destination",flush=True)
        def stress(i):
            start=time.perf_counter()
            transfer(vless,vhead,bytes(2),payload)
            return (time.perf_counter()-start)*1000
        started=time.perf_counter()
        with concurrent.futures.ThreadPoolExecutor(32) as pool:
            samples=sorted(pool.map(stress,range(256)))
        elapsed=time.perf_counter()-started
        rss=next(row for row in pathlib.Path(f"/proc/{proc.pid}/status").read_text().splitlines() if row.startswith("VmRSS"))
        print(f"PASS loopback VLESS 32 workers 256 x 128KiB echo {elapsed:.3f}s p95={samples[243]:.2f}ms {rss}",flush=True)
        print("PASS VLESS UDP framing and full-duplex payloads",flush=True)
        transfer(trojan, thead, b"", payload)
        transfer(mixed, http, b"HTTP/1.1 200 Connection Established\r\n\r\n", payload)
        client = {
            "inbounds": [inbound("socks", local, {"auth": "noauth"})],
            "outbounds": [{"protocol": "vless", "settings": {"vnext": [{
                "address": HOST, "port": vless,
                "users": [{"id": str(USER), "encryption": "none"}],
            }]}}],
        }
        def through_xray():
            with running(xray, client, root):
                with socket.create_connection((HOST, local), timeout=5) as s, s.makefile("rb") as reader:
                    s.sendall(b"\5\1\0")
                    assert reader.read(2) == b"\5\0"
                    s.sendall(b"\5\1\0" + dest)
                    header = reader.read(4)
                    assert header[:2] == b"\5\0"
                    reader.read({1: 4, 4: 16}[header[3]] + 2)
                    s.sendall(payload)
                    assert reader.read(len(payload)) == payload
    
        through_xray()
        client["inbounds"][0]["settings"]["udp"]=True
        with running(xray,client,root), socket.socket(socket.AF_INET,socket.SOCK_DGRAM) as peer, socket.socket(socket.AF_INET,socket.SOCK_DGRAM) as app, socket.create_connection((HOST,local),timeout=5) as ctl:
            peer.bind((HOST,0))
            peer.settimeout(5)
            app.settimeout(5)
            ctl.sendall(b"\5\1\0")
            assert ctl.recv(2,socket.MSG_WAITALL)==b"\5\0"
            ctl.sendall(b"\5\3\0\1"+bytes(6))
            reply=ctl.recv(10,socket.MSG_WAITALL)
            assert reply[:4]==b"\5\0\0\1"
            for packet in (b"xudp",os.urandom(1100)):
                app.sendto(bytes(3)+dest[:-2]+struct.pack("!H",peer.getsockname()[1])+packet,(HOST,int.from_bytes(reply[8:],"big")))
                data,addr=peer.recvfrom(65536)
                assert data==packet
                peer.sendto(data[::-1],addr)
                assert app.recv(65536)[10:]==packet[::-1]
        print("PASS Xray SOCKS UDP -> VLESS -> Rust",flush=True)
    udp_proxy_check(core,config,root,vless)
    cert = root / "cert.pem"
    key = root / "key.pem"
    subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
                    "-keyout", key, "-out", cert, "-nodes", "-days", "1", "-subj", "/CN=localhost",
                    "-addext", "subjectAltName=DNS:localhost"], check=True, timeout=10)
    tls = {"network": "tcp", "security": "tls", "tlsSettings": {
        "certificates": [{"certificateFile": str(cert), "keyFile": str(key)}]}}
    config["inbounds"][0]["streamSettings"] = tls
    config["inbounds"][1]["streamSettings"] = {**tls, "network": "ws", "wsSettings": {"path": "/test"}}
    ctx = ssl.create_default_context(cafile=str(cert))
    with running(core, config, root):
        with socket.create_connection((HOST, vless), timeout=5) as raw:
            with ctx.wrap_socket(raw, server_hostname="localhost") as sock, sock.makefile("rb") as stream:
                sock.sendall(vhead + payload)
                assert stream.read(2) == b"\0\0"
                assert stream.read(len(payload)) == payload
        for path in ["/wrong", "/test"]:
            with socket.create_connection((HOST, trojan), timeout=5) as raw:
                with ctx.wrap_socket(raw, server_hostname="localhost") as sock, sock.makefile("rb") as stream:
                    sock.sendall((f"GET {path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n"
                                  "Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
                                  "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").encode())
                    status = stream.readline()
                    if path == "/wrong":
                        assert b"404" in status, status
                        continue
                    assert b"101" in status, status
                    while stream.readline() not in (b"\r\n", b""):
                        pass
                    for data in (thead[:12], thead[12:] + b"ping"):
                        mask = os.urandom(4)
                        sock.sendall(bytes([0x82, 128 + len(data)]) + mask +
                                     bytes(x ^ mask[i % 4] for i, x in enumerate(data)))
                    received = b""
                    while len(received) < 4:
                        opcode, length = stream.read(2)
                        assert opcode == 0x82 and 0 < length <= 4
                        received += stream.read(length)
                    assert received == b"ping"
    print("PASS VLESS TLS, Trojan WebSocket TLS, wrong path and split WebSocket messages")
    for inbound_config in config["inbounds"]:
        inbound_config.pop("streamSettings", None)
    os.environ["XUI_DIAGNOSTIC"] = "1"
    os.environ["SSL_CERT_FILE"] = str(cert)
    for name, opts in [
        ("httpupgrade", {"path": "/test"}),
        ("grpc", {"serviceName": "check"}),
        ("grpc", {"serviceName": "check", "multiMode": True}),
        ("xhttp", {"mode": "packet-up", "path": "/stream"}),
        ("xhttp", {"mode": "stream-up", "path": "/stream"}),
        ("xhttp", {"mode": "stream-one", "path": "/stream"}),
    ]:
        print("checking Xray client", name, opts, flush=True)
        stream = {"network": name, name + "Settings": opts}
        send = dict(stream)
        if name == "xhttp":
            stream.update(security="tls", tlsSettings=tls["tlsSettings"])
            send.update(security="tls", tlsSettings={"serverName": "localhost", "alpn": ["h2"],
                "certificates": [{"certificateFile": str(cert), "usage": "verify"}]})
            client["log"] = {"loglevel": "info"}
        config["inbounds"][0]["streamSettings"] = stream
        client["outbounds"][0]["streamSettings"] = send
        with running(core, config, root):
            through_xray()
        print("PASS Xray -> Rust", name, opts)
    for mode, proto in [("packet-up","plain"),("stream-one","h3"),("packet-up","h3"),("stream-up","h3")]:
        opts={"network":"xhttp","xhttpSettings":{"path":"/stream","mode":mode}}
        stream,send=dict(opts),dict(opts)
        if proto=="h3":
            stream.update(security="tls",tlsSettings={**tls["tlsSettings"],"alpn":["h3","h2"]})
            send.update(security="tls",tlsSettings={"serverName":"localhost","alpn":["h3"],
                "certificates":[{"certificateFile":str(cert),"usage":"verify"}]})
        config["inbounds"][0]["streamSettings"]=stream
        client["outbounds"][0]["streamSettings"]=send
        with running(core, config, root):
            through_xray()
            if proto=="plain": split_order(vless,vhead)
        print("PASS Xray -> Rust XHTTP",mode,proto)
    config["inbounds"][0].pop("streamSettings")
    original = config["inbounds"][0]
    import base64
    import copy
    second=str(uuid.uuid4())
    send = {"address":HOST,"port":vless,"users":[{"id":str(USER),"security":"aes-128-gcm"}]}
    client["outbounds"][0] = {"protocol":"vmess","settings":{"vnext":[send]}}
    config["inbounds"][0] = inbound("vmess",vless,{"clients":[{"id":second},{"id":str(USER)}]})
    with running(core,config,root):
        through_xray()
        send["users"][0]["id"]=second
        through_xray()
        echo.contacted.clear()
        send["users"][0]["id"]=str(uuid.uuid4())
        try:
            through_xray()
        except (ConnectionResetError, EOFError, AssertionError):
            pass
        else:
            raise AssertionError("unknown VMess identity accepted")
        assert not echo.contacted.wait(0.2)
    print("PASS Xray -> Rust VMess AEAD two accounts and rejection",flush=True)
    flow="xtls-rprx-vision"
    send["users"]=[{"id":str(USER),"flow":flow,"encryption":"none"}]
    client["outbounds"][0]={"protocol":"vless","settings":{"vnext":[send]},
        "streamSettings":{"network":"tcp","security":"tls","tlsSettings":{"serverName":"localhost",
        "certificates":[{"certificateFile":str(cert),"usage":"verify"}]}}}
    item=copy.deepcopy(original)
    item["settings"]["clients"][0]["flow"]=flow
    item["settings"]["clients"].insert(0,{"id":second,"flow":flow})
    item["streamSettings"]=tls
    config["inbounds"][0]=item
    with running(core,config,root):
        through_xray()
    print("PASS Xray -> Rust Vision TLS",flush=True)
    def b64(data):
        return base64.urlsafe_b64encode(data[-32:]).decode().rstrip("=")
    priv=subprocess.check_output(["openssl","genpkey","-algorithm","X25519","-outform","DER"])
    pub=subprocess.check_output(["openssl","pkey","-inform","DER","-pubout","-outform","DER"],input=priv)
    dest_port=available_port()
    sid="0123456789abcdef"
    dest_proc=subprocess.Popen(["openssl","s_server","-accept",f"{HOST}:{dest_port}","-tls1_3",
        "-cert",cert,"-key",key,"-alpn","h2,http/1.1","-www","-quiet"],stdout=subprocess.DEVNULL)
    try:
        with wait_ready(dest_proc,dest_port):
            pass
        item["streamSettings"]={"network":"tcp","security":"reality","realitySettings":{
            "serverNames":["localhost"],"privateKey":b64(priv),"target":f"localhost:{dest_port}","shortIds":[sid]}}
        client["outbounds"][0]["streamSettings"]={"network":"tcp","security":"reality","realitySettings":{
            "serverName":"localhost","password":b64(pub),"publicKey":b64(pub),"shortId":sid,"fingerprint":"chrome"}}
        for mode in [flow,""]:
            for user in item["settings"]["clients"]: user["flow"]=mode
            send["users"][0]["flow"]=mode
            with running(core,config,root):
                through_xray()
                send["users"][0]["id"]=second
                through_xray()
                send["users"][0]["id"]=str(USER)
            print("PASS Xray -> Rust REALITY two accounts",mode,flush=True)
    finally:
        dest_proc.terminate()
        dest_proc.wait(timeout=5)
    for cipher in ["aes-128-gcm", "aes-256-gcm", "chacha20-ietf-poly1305"]:
        config["inbounds"][0] = inbound("shadowsocks", vless, {"method": cipher, "clients": [
            {"password": "test-only-one", "email": "one"},
            {"password": PASSWORD, "email": "two"},
        ]})
        client["outbounds"][0] = {"protocol": "shadowsocks", "settings": {"servers": [
            {"address": HOST, "port": vless, "method": cipher, "password": PASSWORD}
        ]}}
        with running(core, config, root):
            through_xray()
        print("PASS Xray -> Rust Shadowsocks", cipher)
    config["inbounds"][0] = original
    echo.contacted.clear()
    config["outbounds"].append({"tag": "missing", "protocol": "socks", "settings": {
        "servers": [{"address": HOST, "port": dead}]}})
    config["routing"] = {"rules": [{"type": "field", "inboundTag": ["vless"], "outboundTag": "missing"}]}
    with running(core, config, root):
        rejected(vless, vhead)
        assert not echo.contacted.wait(0.25)
    for bad in ({"streamSettings": {"security": "reality", "network": "tcp"}},
                {"streamSettings": {"network": "ws"}}):
        config["inbounds"][0].update(bad)
        path = root / "unsupported.json"
        path.write_text(json.dumps(config))
        assert subprocess.run([core, "run", "-test", "-c", path], timeout=5).returncode != 0
    many_routes(root, core)
    print("PASS native TCP, Xray VLESS client, credentials, SOCKS outage and unsupported transports")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory, socketserver.ThreadingTCPServer((HOST, 0), Echo) as echo:
        echo.contacted = threading.Event()
        threading.Thread(target=echo.serve_forever, daemon=True).start()
        try:
            check(pathlib.Path(directory), echo, *[pathlib.Path(p).resolve(strict=True) for p in sys.argv[1:]])
        finally:
            echo.shutdown()
