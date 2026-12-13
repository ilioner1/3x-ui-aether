//! Native TCP data plane for the panel supervisor.
#[path = "xui-core/http2.rs"]
mod http2;
#[path="xui-core/xhttp.rs"]
mod xhttp;
#[path="xui-core/xudp.rs"]
mod xudp;
#[path = "xui-core/policy.rs"]
mod policy;
#[path = "xui-core/usage.rs"]
mod usage;
use serde_json::Value;
use sha2::{Digest, Sha224};
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{copy_bidirectional, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};
use usage::{Account, Meter};

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or unsupported protocol or configuration",
    )
}
fn require(condition: bool) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(invalid())
    }
}
fn fields(v: &Value, allowed: &[&str]) -> io::Result<()> {
    require(
        v.as_object()
            .is_some_and(|o| o.keys().all(|k| allowed.contains(&k.as_str()))),
    )
}
fn list(v: &Value) -> io::Result<&Vec<Value>> {
    v.as_array().ok_or_else(invalid)
}
fn string(v: &Value) -> io::Result<&str> {
    v.as_str().filter(|s| !s.is_empty()).ok_or_else(invalid)
}
fn addr(host: &Value, port: &Value) -> io::Result<SocketAddr> {
    let port = port
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .filter(|p| *p > 0)
        .ok_or_else(invalid)?;
    Ok(SocketAddr::new(
        string(host)?.parse().map_err(|_| invalid())?,
        port,
    ))
}

#[derive(Clone, Copy)]
enum Exit {
    Deny,
    Direct,
    Public,
    Socks(SocketAddr),
}
struct Credential {
    key: Vec<u8>,
    account: Arc<Account>,
}
#[path = "xui-core/shadows.rs"]
mod shadows;
#[path="xui-core/protocol.rs"]
mod protocol;
enum Auth {
    Protocol(protocol::Protocol),
    Shadowsocks(shadows::Users),
    Socks,
    Http,
    Mixed,
    Vless(Vec<Credential>),
    Trojan(Vec<Credential>),
}
struct Listener {
    meter: Option<Meter>,
    deny_private: bool,
    deny_torrent: bool,
    stream_limit: Arc<Semaphore>,
    transport: Transport,
    bind: SocketAddr,
    auth: Auth,
    exit: Exit,
}

fn credentials(settings: &Value, vless: bool, tag: &str) -> io::Result<Vec<Credential>> {
    fields(settings, &["clients", "decryption"])?;
    require(settings["decryption"].is_null() || settings["decryption"] == "none")?;
    let mut keys = Vec::new();
    for c in list(&settings["clients"])? {
        let key = if vless {
            fields(c, &["id", "email", "flow", "level"])?;
            require(c["flow"].is_null() || c["flow"] == "")?;
            let id = uuid::Uuid::parse_str(string(&c["id"])?).map_err(|_| invalid())?;
            id.as_bytes().to_vec()
        } else {
            fields(c, &["password", "email", "level"])?;
            let hash = Sha224::digest(string(&c["password"])?.as_bytes());
            data_encoding::HEXLOWER.encode(&hash).into_bytes()
        };
        require(!keys.iter().any(|other: &Credential| other.key == key))?;
        let raw = string(&c[if vless { "id" } else { "password" }])?;
        keys.push(Credential {
            key,
            account: Arc::new(Account {
                email: c["email"].as_str().unwrap_or_default().to_owned(),
                inbound: tag.to_owned(),
                vless,
                credential: sha2::Sha256::digest(raw.as_bytes()).into(),
            }),
        });
    }
    Ok(keys)
}
fn configure(config: &Value) -> io::Result<Vec<Listener>> {
    fields(config, &["inbounds", "outbounds", "routing", "log"])?;
    let mut exits = HashMap::new();
    let mut default = None;
    for o in list(&config["outbounds"])? {
        fields(o, &["tag", "protocol", "settings"])?;
        let settings = &o["settings"];
        let exit = match string(&o["protocol"])? {
            "blackhole" => Exit::Deny,
            "freedom" if settings.is_null() || settings == &serde_json::json!({}) => Exit::Direct,
            "freedom" if policy::final_rules(settings) => Exit::Public,
            "socks" => {
                fields(settings, &["servers"])?;
                let [server] = list(&settings["servers"])?.as_slice() else {
                    return Err(invalid());
                };
                fields(server, &["address", "port"])?;
                Exit::Socks(addr(&server["address"], &server["port"])?)
            }
            _ => return Err(invalid()),
        };
        default.get_or_insert(exit);
        require(exits.insert(string(&o["tag"])?, exit).is_none())?;
    }
    let default = default.ok_or_else(invalid)?;
    let mut rules = HashMap::new();
    let mut flags = (false, false);
    if let Some(routing) = config.get("routing") {
        fields(routing, &["rules", "domainStrategy"])?;
        require(routing["domainStrategy"].is_null() || routing["domainStrategy"] == "AsIs")?;
        for rule in list(&routing["rules"])? {
            if matches!(exits.get(string(&rule["outboundTag"])?), Some(Exit::Deny)) {
                if rule["ip"] == serde_json::json!(["geoip:private"]) && rule["type"] == "field" {
                    fields(rule, &["type", "ip", "outboundTag"])?;
                    flags.0 = true;
                    continue;
                }
                if rule["protocol"] == serde_json::json!(["bittorrent"]) && rule["type"] == "field"
                {
                    fields(rule, &["type", "protocol", "outboundTag"])?;
                    flags.1 = true;
                    continue;
                }
            }
            fields(rule, &["type", "inboundTag", "outboundTag"])?;
            require(rule["type"] == "field")?;
            let exit = *exits
                .get(string(&rule["outboundTag"])?)
                .ok_or_else(invalid)?;
            for tag in list(&rule["inboundTag"])? {
                rules.entry(string(tag)?).or_insert((exit, flags));
            }
        }
    }
    let stream_limit = Arc::new(Semaphore::new(2048));
    let mut result = Vec::new();
    let mut tags = std::collections::HashSet::new();
    for i in list(&config["inbounds"])? {
        fields(
            i,
            &[
                "tag",
                "listen",
                "port",
                "protocol",
                "settings",
                "streamSettings",
                "sniffing",
            ],
        )?;
        if let Some(sniff) = i.get("sniffing") {
            require(*sniff == serde_json::json!({}) || sniff["enabled"] == false)?;
        }
        let bind = addr(&i["listen"], &i["port"])?;
        let special=protocol::needed(i);
        let transport = if special{Transport::default()}else{i
            .get("streamSettings")
            .map(transport)
            .transpose()?
            .unwrap_or_default()};
        let tag = string(&i["tag"])?;
        let settings = &i["settings"];
        let auth = if special {Auth::Protocol(protocol::Protocol::new(i,bind)?)}else{match string(&i["protocol"])? {
            "vless" => Auth::Vless(credentials(settings, true, tag)?),
            "shadowsocks" => Auth::Shadowsocks(shadows::Users::parse(settings, tag, bind)?),
            "trojan" => Auth::Trojan(credentials(settings, false, tag)?),
            p @ ("socks" | "mixed" | "http") => {
                require(bind.ip().is_loopback())?;
                fields(settings, &["auth", "udp"])?;
                require(settings["auth"].is_null() || settings["auth"] == "noauth")?;
                require(settings["udp"].is_null() || settings["udp"] == false)?;
                match p {
                    "socks" => Auth::Socks,
                    "mixed" => Auth::Mixed,
                    _ => Auth::Http,
                }
            }
            _ => return Err(invalid()),
        }};
        let (exit, (deny_private, deny_torrent)) =
            rules.get(tag).copied().unwrap_or((default, flags));
        require(tags.insert(tag))?;
        result.push(Listener {
            stream_limit: stream_limit.clone(),
            transport,
            bind,
            auth,
            exit,
            deny_private,
            deny_torrent,
            meter: None,
        });
    }

    Ok(result)
}

struct Target {
    host: String,
    port: u16,
}
async fn target(s: &mut (impl AsyncRead + AsyncWrite + Unpin), vless: bool) -> io::Result<Target> {
    let port = if vless { s.read_u16().await? } else { 0 };
    let kind = s.read_u8().await?;
    let host = match (kind, vless) {
        (1, _) => std::net::Ipv4Addr::from(s.read_u32().await?).to_string(),
        (3, true) | (4, false) => std::net::Ipv6Addr::from(s.read_u128().await?).to_string(),
        (2, true) | (3, false) => {
            let mut bytes = vec![0; s.read_u8().await? as usize];
            s.read_exact(&mut bytes).await?;
            require(
                !bytes.is_empty()
                    && bytes
                        .iter()
                        .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(c)),
            )?;
            String::from_utf8(bytes).map_err(|_| invalid())?
        }
        _ => return Err(invalid()),
    };
    let port = if vless { port } else { s.read_u16().await? };
    Ok(Target { host, port })
}
async fn http(s: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> io::Result<Target> {
    let mut header = vec![b'C'];
    while !header.ends_with(b"\r\n\r\n") {
        require(header.len() < 8192)?;
        header.push(s.read_u8().await?);
    }
    let line = std::str::from_utf8(&header)
        .map_err(|_| invalid())?
        .lines()
        .next()
        .ok_or_else(invalid)?;
    let mut parts = line.split_whitespace();
    require(parts.next() == Some("CONNECT"))?;
    let (name, port) = parts
        .next()
        .and_then(|v| v.rsplit_once(':'))
        .ok_or_else(invalid)?;
    require(matches!(parts.next(), Some("HTTP/1.1" | "HTTP/1.0")) && parts.next().is_none())?;
    let host = url::Host::parse(name).map_err(|_| invalid())?.to_string();
    Ok(Target {
        host: host.trim_matches(['[', ']']).to_owned(),
        port: port.parse().map_err(|_| invalid())?,
    })
}
async fn authenticate(
    s: &mut (impl AsyncRead + AsyncWrite + Unpin),
    keys: &[Credential],
    account: &mut Option<Arc<Account>>,
    len: usize,
) -> io::Result<()> {
    let mut input = vec![0; len];
    s.read_exact(&mut input).await?;
    let mut found = 0;
    for key in keys {
        if input.ct_eq(&key.key).unwrap_u8() == 1 {
            *account = Some(key.account.clone());
            found = 1;
        }
    }
    require(found == 1)
}
async fn request(
    s: &mut (impl AsyncRead + AsyncWrite + Unpin),
    auth: &Auth,
    account: &mut Option<Arc<Account>>,
    command_type:&mut u16,
) -> io::Result<(Target, &'static [u8])> {
    match auth {
        Auth::Vless(keys) => {
            require(s.read_u8().await? == 0)?;
            authenticate(s, keys, account, 16).await?;
            let command=s.read_u16().await?;
            require(matches!(command,1..=3))?;
            *command_type=command;
            if command==3{return Ok((Target{host:String::new(),port:0},&[0,0]));}
            Ok((target(s, true).await?, &[0, 0]))
        }
        Auth::Trojan(keys) => {
            authenticate(s, keys, account, 56).await?;
            require(s.read_u16().await? == 0x0d0a && s.read_u8().await? == 1)?;
            let dest = target(s, false).await?;
            require(s.read_u16().await? == 0x0d0a)?;
            Ok((dest, &[]))
        }
        _ => {
            let first = s.read_u8().await?;
            if first == b'C' && !matches!(auth, Auth::Socks) {
                return Ok((
                    http(s).await?,
                    b"HTTP/1.1 200 Connection Established\r\n\r\n",
                ));
            }
            require(first == 5 && !matches!(auth, Auth::Http))?;
            let mut methods = vec![0; s.read_u8().await? as usize];
            s.read_exact(&mut methods).await?;
            if !methods.contains(&0) {
                s.write_all(&[5, 255]).await?;
                return Err(invalid());
            }
            s.write_all(&[5, 0]).await?;
            require(s.read_u16().await? == 0x0501 && s.read_u8().await? == 0)?;
            Ok((target(s, false).await?, &[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]))
        }
    }
}

#[path="xui-core/udp.rs"]
mod udp;
fn encode_target(req:&mut Vec<u8>,dest:&Target)->io::Result<()>{
    match dest.host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            req.push(1);
            req.extend(ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            req.push(4);
            req.extend(ip.octets());
        }
        Err(_) => {
            req.push(3);
            req.push(u8::try_from(dest.host.len()).map_err(|_| invalid())?);
            req.extend(dest.host.as_bytes());
        }
    }
    req.extend(dest.port.to_be_bytes());
    Ok(())
}
async fn dial(dest: Target, exit: Exit) -> io::Result<TcpStream> {
    require(dest.port != 0)?;
    let proxy = match exit {
        Exit::Deny => return Err(io::ErrorKind::PermissionDenied.into()),
        Exit::Public => return policy::direct(&dest).await,
        Exit::Direct => return TcpStream::connect((dest.host.as_str(), dest.port)).await,
        Exit::Socks(addr) => addr,
    };
    let mut s = TcpStream::connect(proxy).await?;
    s.write_all(&[5, 1, 0]).await?;
    require(s.read_u16().await? == 0x0500)?;
    let mut req = vec![5, 1, 0];
    encode_target(&mut req,&dest)?;
    s.write_all(&req).await?;
    require(s.read_u16().await? == 0x0500 && s.read_u8().await? == 0)?;
    target(&mut s, false).await?;
    Ok(s)
}
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::{
    rustls::{
        pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
        ServerConfig,
    },
    TlsAcceptor,
};
use tokio_tungstenite::tungstenite::{
    handshake::server::{ErrorResponse, Request, Response},
    Message,
};

trait Duplex: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Duplex for T {}
type Channel = Box<dyn Duplex>;

#[derive(Default)]
struct Transport {
    tls: Option<TlsAcceptor>,
    ws: Option<String>,
    host: Option<String>,
    upgrade: Option<String>,
    grpc: Option<String>,
    xhttp: Option<xhttp::Config>,
    quic: Option<quinn::ServerConfig>,
}
fn transport(stream: &Value) -> io::Result<Transport> {
    fields(
        stream,
        &[
            "network",
            "security",
            "tlsSettings",
            "wsSettings",
            "httpupgradeSettings",
            "grpcSettings",
            "xhttpSettings",
        ],
    )?;
    let mut transport = Transport::default();
    match stream["network"].as_str() {
        Some("raw" | "tcp") if stream["wsSettings"].is_null() => {}
        Some("grpc") => {
            let grpc = &stream["grpcSettings"];
            fields(grpc, &["serviceName", "multiMode"])?;
            let service = string(&grpc["serviceName"])?;
            require(!service.contains('/'))?;
            transport.grpc = Some(service.to_owned());
        }
        Some("xhttp") => {
            let x = &stream["xhttpSettings"];
            transport.xhttp=Some(xhttp::Config::new(x)?);
            transport.host=x["host"].as_str().filter(|s|!s.is_empty()).map(str::to_owned);
        }
        Some("httpupgrade") => {
            let up = &stream["httpupgradeSettings"];
            fields(up, &["path", "host"])?;
            let path = string(&up["path"])?;
            require(path.starts_with('/'))?;
            transport.upgrade = Some(path.to_owned());
            transport.host = up["host"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        Some("ws") => {
            let ws = &stream["wsSettings"];
            fields(ws, &["path", "host"])?;
            transport.host = ws["host"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let path = string(&ws["path"])?;
            require(path.starts_with('/') && !path.contains(['?', '#']))?;
            transport.ws = Some(path.to_owned());
        }
        _ => return Err(invalid()),
    }
    if stream["security"] == "tls" {
        let tls = &stream["tlsSettings"];
        fields(tls, &["certificates", "alpn"])?;
        let [cert] = list(&tls["certificates"])?.as_slice() else {
            return Err(invalid());
        };
        fields(cert, &["certificateFile", "keyFile"])?;
        let chain = CertificateDer::pem_file_iter(string(&cert["certificateFile"])?)
            .map_err(|_| invalid())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| invalid())?;
        let key = PrivateKeyDer::from_pem_file(string(&cert["keyFile"])?).map_err(|_| invalid())?;
        let provider = tokio_rustls::rustls::crypto::ring::default_provider();
        let mut cfg = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|_| invalid())?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .map_err(|_| invalid())?;
        if let Some(alpn) = tls.get("alpn") {
            for protocol in list(alpn)? {
                let name = string(protocol)?;
                require(transport.ws.is_none() || name == "http/1.1")?;
                require(name.len() <= 255)?;
                cfg.alpn_protocols.push(name.as_bytes().to_vec());
            }
        }
        if transport.xhttp.is_some() {
            if cfg.alpn_protocols.iter().any(|p|p==b"h3"){
                let mut udp_tls=cfg.clone();
                udp_tls.alpn_protocols=vec![b"h3".to_vec()];
                let crypto=quinn::crypto::rustls::QuicServerConfig::try_from(udp_tls).map_err(|_|invalid())?;
                let mut quic=quinn::ServerConfig::with_crypto(Arc::new(crypto));
                let mut limits=quinn::TransportConfig::default();
                limits.max_concurrent_bidi_streams(64u32.into()).max_concurrent_uni_streams(8u32.into());
                quic.transport_config(Arc::new(limits));
                transport.quic=Some(quic);
                cfg.alpn_protocols.retain(|p|p!=b"h3");
                require(!cfg.alpn_protocols.is_empty())?;
            }
            if cfg.alpn_protocols.is_empty(){cfg.alpn_protocols=vec![b"h2".to_vec(),b"http/1.1".to_vec()];}
            require(cfg.alpn_protocols.iter().all(|p|p==b"h2"||p==b"http/1.1"))?;
        }
        if transport.grpc.is_some() {
            require(
                cfg.alpn_protocols.is_empty() || cfg.alpn_protocols.iter().any(|p| p == b"h2"),
            )?;
            cfg.alpn_protocols = vec![b"h2".to_vec()];
        }
        transport.tls = Some(TlsAcceptor::from(Arc::new(cfg)));
    } else {
        require(
            stream["tlsSettings"].is_null()
                && (stream["security"].is_null() || stream["security"] == "none"),
        )?;
    }
    Ok(transport)
}

async fn http_upgrade(client: &mut Channel, expected: &str, host: Option<&str>) -> io::Result<()> {
    let mut buf = Vec::new();
    while !buf.ends_with(b"\r\n\r\n") {
        require(buf.len() < 16384)?;
        buf.push(client.read_u8().await?);
    }
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    require(request.parse(&buf).map_err(|_| invalid())?.is_complete())?;
    require(
        request.method == Some("GET")
            && request.path.and_then(|p| p.split('?').next()) == Some(expected),
    )?;
    let get = |name: &str| {
        request
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value)
    };
    if let Some(host) = host {
        require(get("host") == Some(host.as_bytes()))?;
    }
    require(get("upgrade").is_some_and(|v| v.eq_ignore_ascii_case(b"websocket")))?;
    require(get("connection").is_some_and(|v| v.eq_ignore_ascii_case(b"upgrade")))?;
    let mut response = String::from(
        "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n",
    );
    if let Some(key) = get("sec-websocket-key") {
        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key);
        response.push_str(&format!("Sec-WebSocket-Accept: {accept}\r\n"));
    }
    response.push_str("\r\n");
    client.write_all(response.as_bytes()).await
}

async fn handle(client: TcpStream, listener: Arc<Listener>) -> io::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    if let Auth::Protocol(p)=&listener.auth{return p.run(client,&listener,deadline).await;}
    let mut client: Channel = if let Some(tls) = &listener.transport.tls {
        Box::new(tokio::time::timeout_at(deadline, tls.accept(client)).await??)
    } else {
        Box::new(client)
    };
    if listener.transport.xhttp.is_some(){return xhttp::tcp(client,listener).await;}
    if listener.transport.grpc.is_some() {
        return http2::run(client, listener, deadline).await;
    }
    if let Some(path) = listener.transport.upgrade.as_deref() {
        tokio::time::timeout_at(
            deadline,
            http_upgrade(&mut client, path, listener.transport.host.as_deref()),
        )
        .await??;
    }
    let Some(path) = listener.transport.ws.as_deref() else {
        return relay(client, &listener, deadline).await;
    };
    let verify = |req: &Request, res: Response| {
        let host_ok = listener.transport.host.as_ref().is_none_or(|host| {
            req.headers()
                .get("host")
                .is_some_and(|h| h.as_bytes() == host.as_bytes())
        });
        if req.uri().path() == path && host_ok {
            Ok(res)
        } else {
            let mut error = ErrorResponse::new(None);
            *error.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::NOT_FOUND;
            Err(error)
        }
    };
    let mut cfg = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    cfg.max_message_size = Some(1024 * 1024);
    cfg.max_frame_size = cfg.max_message_size;
    cfg.write_buffer_size = 8192;
    let ws = tokio::time::timeout_at(
        deadline,
        tokio_tungstenite::accept_hdr_async_with_config(client, verify, Some(cfg)),
    )
    .await?
    .map_err(|_| invalid())?;
    let (mut sender, mut receiver) = ws.split();
    let (inner, wire) = tokio::io::duplex(32768);
    let (mut reader, mut writer) = tokio::io::split(wire);
    let receive = async {
        while let Some(frame) = receiver.next().await {
            match frame.map_err(|_| invalid())? {
                Message::Binary(bytes) => writer.write_all(&bytes).await?,
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) => {}
                _ => return Err(invalid()),
            }
        }
        writer.shutdown().await
    };
    let send = async {
        let mut buf = [0; 16384];
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            sender
                .send(Message::binary(buf[..n].to_vec()))
                .await
                .map_err(|_| invalid())?;
        }
        sender.close().await.map_err(|_| invalid())
    };
    // The relay owns the inner stream. Drain its final response after EOF.
    let forward = relay(Box::new(inner), &listener, deadline);
    tokio::select! {
        result=receive=>result,
        result=async {tokio::try_join!(forward,send).map(|_|())}=>result,
    }
}

async fn pump(
    mut source: impl AsyncRead + Unpin,
    mut sink: impl AsyncWrite + Unpin,
    account: Option<(&Meter, &Arc<Account>)>,
    upload: bool,
    mut filter: bool,
) -> io::Result<()> {
    let mut buf = vec![0u8; 32768];
    let mut prefix = 0;
    let marker = b"\x13BitTorrent protocol";
    loop {
        let count = source.read(&mut buf[prefix..]).await?;
        if count == 0 && prefix == 0 {
            return sink.shutdown().await;
        }
        let n = prefix + count;
        if filter && prefix < marker.len() && marker.starts_with(&buf[..n.min(marker.len())]) {
            require(n < marker.len())?;
            if count > 0 {
                prefix = n;
                continue;
            }
        }
        let admitted = if let Some((meter, person)) = account {
            meter.admit(person, upload, n).await?
        } else {
            n
        };
        sink.write_all(&buf[..admitted]).await?;
        sink.flush().await?;
        require(admitted == n)?;
        prefix = 0;
        filter = false;
    }
}
fn checked_exit(listener:&Listener,host:&str)->io::Result<Exit>{
    if listener.deny_private{
        if let Ok(ip)=host.parse::<IpAddr>(){require(policy::public(ip))?;}
        if matches!(listener.exit,Exit::Direct){return Ok(Exit::Public);}
    }
    Ok(listener.exit)
}
async fn relay(
    mut client: Channel,
    listener: &Listener,
    deadline: tokio::time::Instant,
) -> io::Result<()> {
    let mut user = None;
    let (mut client, remote, user) = tokio::time::timeout_at(deadline, async move {
        let mut command_type=1;
        let (dest, response) = if let Auth::Shadowsocks(users) = &listener.auth {
            let (decrypted, dest, account) = users.accept(client).await?;
            client = decrypted;
            user = Some(account);
            (dest, &[] as &[u8])
        } else {
            request(&mut client, &listener.auth, &mut user,&mut command_type).await?
        };
        if let Some((meter, person)) = listener.meter.as_ref().zip(user.as_ref()) {
            meter.admit(person, true, 0).await?;
        }
        if command_type==3{
            client.write_all(response).await?;
            return Ok((client,None,user));
        }
        let exit=checked_exit(listener,&dest.host)?;
        let remote=if command_type==2{Err(udp::Association::open(dest,exit).await?)}else{Ok(dial(dest,exit).await?)};
        client.write_all(response).await?;
        Ok::<_, io::Error>((client, Some(remote), user))
    })
    .await??;
    let account = listener.meter.as_ref().zip(user.as_ref());
    let Some(remote)=remote else{return xudp::run(client,listener,user).await;};
    let mut remote=match remote{Ok(s)=>s,Err(udp)=>return udp.run(client,account,listener.deny_torrent).await};
    if account.is_none() && !listener.deny_torrent {
        copy_bidirectional(&mut client, &mut remote).await?;
    } else {
        let (cr, cw) = tokio::io::split(client);
        let (rr, rw) = remote.split();
        tokio::try_join!(
            pump(cr, rw, account, true, listener.deny_torrent),
            pump(rr, cw, account, false, false)
        )?;
    }
    Ok(())
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    let mut args: Vec<_> = std::env::args_os().skip(1).collect();
    let meter = if args.len() == 4 && args[2] == "--managed-db" && args[0] == "-c" {
        let path = args.pop().ok_or_else(invalid)?;
        args.pop();
        Some(Meter::open(std::path::Path::new(&path))?)
    } else {
        None
    };
    let (test, path) = match args.as_slice() {
        [flag, path] if flag == "-c" => (false, path),
        [run, flag, path] if run == "run" && flag == "-c" => (false, path),
        [run, test, flag, path] if run == "run" && test == "-test" && flag == "-c" => (true, path),
        _ => return Err(invalid()),
    };
    let mut cfg: Value =
        serde_json::from_reader(std::fs::File::open(path)?).map_err(|_| invalid())?;
    let metrics = policy::native_template(&mut cfg)?;
    let listeners = configure(&cfg)?;
    require(metrics.is_some() || !listeners.is_empty())?;
    if test {
        return Ok(());
    }
    let mut bound = Vec::new();
    for mut item in listeners {
        if meter.is_some() {
            if let Auth::Protocol(p)=&item.auth{require(p.users.iter().all(|u|!u.email.is_empty()))?;}
            if let Auth::Vless(keys) | Auth::Trojan(keys) = &item.auth {
                require(keys.iter().all(|k| !k.account.email.is_empty()))?;
            }
        }
        item.meter = meter.clone();
        bound.push((TcpListener::bind(item.bind).await?, Arc::new(item)));
    }
    let slots = Arc::new(Semaphore::new(2048));
    let mut tasks = tokio::task::JoinSet::new();
    if let Some(bind) = metrics {
        tasks.spawn(policy::metrics(
            TcpListener::bind(bind).await?,
            slots.clone(),
        ));
    }
    for (socket, listener) in bound {
        if listener.transport.xhttp.is_some(){tasks.spawn(xhttp::expire(listener.clone()));}
        if let Some(cfg)=&listener.transport.quic{
            let endpoint=quinn::Endpoint::server(cfg.clone(),listener.bind)?;
            tasks.spawn(xhttp::quic(endpoint,listener.clone(),slots.clone()));
        }
        let slots = slots.clone();
        tasks.spawn(async move {
            loop {
                let (client, _) = match socket.accept().await {
                    Ok(pair) => pair,
                    Err(e) => return Err::<(), _>(e),
                };
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    continue;
                };
                let listener = listener.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = handle(client, listener).await {
                        if std::env::var_os("XUI_DIAGNOSTIC").is_some() {
                            eprintln!("Transport: {:?}", e.kind());
                        }
                    }
                });
            }
        });
    }
    tasks
        .join_next()
        .await
        .ok_or_else(invalid)?
        .map_err(io::Error::other)?
}
