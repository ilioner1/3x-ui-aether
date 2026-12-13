//! Native TCP data plane for the panel supervisor.
use std::{collections::HashMap, io, net::{IpAddr, SocketAddr}, sync::Arc, time::Duration};
use serde_json::Value;
use tokio::{io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional}, net::{TcpListener, TcpStream}, sync::Semaphore};
use sha2::{Digest, Sha224};
use subtle::ConstantTimeEq;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid or unsupported protocol or configuration")
}
fn require(condition: bool) -> io::Result<()> {
    if condition { Ok(()) } else { Err(invalid()) }
}
fn fields(v: &Value, allowed: &[&str]) -> io::Result<()> {
    require(v.as_object().is_some_and(|o| o.keys().all(|k| allowed.contains(&k.as_str()))))
}
fn list(v: &Value) -> io::Result<&Vec<Value>> { v.as_array().ok_or_else(invalid) }
fn string(v: &Value) -> io::Result<&str> {
    v.as_str().filter(|s| !s.is_empty()).ok_or_else(invalid)
}
fn addr(host: &Value, port: &Value) -> io::Result<SocketAddr> {
    let port = port.as_u64().and_then(|n| u16::try_from(n).ok()).filter(|p| *p>0).ok_or_else(invalid)?;
    Ok(SocketAddr::new(string(host)?.parse().map_err(|_| invalid())?, port))
}

#[derive(Clone,Copy)]
enum Exit { Deny, Direct, Socks(SocketAddr) }
enum Auth { Socks, Http, Mixed, Vless(Vec<Vec<u8>>), Trojan(Vec<Vec<u8>>) }
struct Listener { bind: SocketAddr, auth: Auth, exit: Exit }

fn credentials(settings: &Value, vless: bool) -> io::Result<Vec<Vec<u8>>> {
    fields(settings,&["clients","decryption"])?;
    require(settings["decryption"].is_null() || settings["decryption"]=="none")?;
    let mut keys=Vec::new();
    for c in list(&settings["clients"])? {
        if vless {
            fields(c,&["id","email","flow","level"])?;
            require(c["flow"].is_null() || c["flow"]=="")?;
            let id=uuid::Uuid::parse_str(string(&c["id"])?).map_err(|_| invalid())?;
            keys.push(id.as_bytes().to_vec());
        } else {
            fields(c,&["password","email","level"])?;
            let hash=Sha224::digest(string(&c["password"])?.as_bytes());
            keys.push(data_encoding::HEXLOWER.encode(&hash).into_bytes());
        }
    }
    Ok(keys)
}
fn configure(config: &Value) -> io::Result<Vec<Listener>> {
    fields(config,&["inbounds","outbounds","routing","log"])?;
    let mut exits=HashMap::new();
    let mut default=None;
    for o in list(&config["outbounds"])? {
        fields(o,&["tag","protocol","settings"])?;
        let settings=&o["settings"];
        let exit=match string(&o["protocol"])? {
            "blackhole"=>Exit::Deny,
            "freedom" if settings.is_null() || settings==&serde_json::json!({})=>Exit::Direct,
            "socks"=>{
                fields(settings,&["servers"])?;
                let [server]=list(&settings["servers"])?.as_slice() else {return Err(invalid())};
                fields(server,&["address","port"])?;
                Exit::Socks(addr(&server["address"],&server["port"])?)
            }
            _=>return Err(invalid()),
        };
        default.get_or_insert(exit);
        require(exits.insert(string(&o["tag"])?,exit).is_none())?;
    }
    let default=default.ok_or_else(invalid)?;
    let mut rules=HashMap::new();
    if let Some(routing)=config.get("routing") {
        fields(routing,&["rules","domainStrategy"])?;
        require(routing["domainStrategy"].is_null() || routing["domainStrategy"]=="AsIs")?;
        for rule in list(&routing["rules"])? {
            fields(rule,&["type","inboundTag","outboundTag"])?;
            require(rule["type"]=="field")?;
            let exit=*exits.get(string(&rule["outboundTag"])?).ok_or_else(invalid)?;
            for tag in list(&rule["inboundTag"])? { rules.entry(string(tag)?).or_insert(exit); }
        }
    }
    let mut result=Vec::new();
    let mut tags=std::collections::HashSet::new();
    for i in list(&config["inbounds"])? {
        fields(i,&["tag","listen","port","protocol","settings","streamSettings"])?;
        let bind=addr(&i["listen"],&i["port"])?;
        if let Some(stream)=i.get("streamSettings") {
            fields(stream,&["network","security"])?;
            require(matches!(stream["network"].as_str(),Some("raw"|"tcp")))?;
            require(stream["security"].is_null() || stream["security"]=="none")?;
        }
        let settings=&i["settings"];
        let auth=match string(&i["protocol"])? {
            "vless"=>Auth::Vless(credentials(settings,true)?),
            "trojan"=>Auth::Trojan(credentials(settings,false)?),
            p @ ("socks"|"mixed"|"http")=>{
                require(bind.ip().is_loopback())?;
                fields(settings,&["auth","udp"])?;
                require(settings["auth"].is_null() || settings["auth"]=="noauth")?;
                require(settings["udp"].is_null() || settings["udp"]==false)?;
                match p { "socks"=>Auth::Socks,"mixed"=>Auth::Mixed,_=>Auth::Http }
            }
            _=>return Err(invalid()),
        };
        let tag=string(&i["tag"])?;
        require(tags.insert(tag))?;
        result.push(Listener{bind,auth,exit:rules.get(tag).copied().unwrap_or(default)});
    }
    require(!result.is_empty())?;
    Ok(result)
}

struct Target { host:String, port:u16 }
async fn target(s:&mut TcpStream,vless:bool)->io::Result<Target> {
    let port=if vless {s.read_u16().await?} else {0};
    let kind=s.read_u8().await?;
    let host=match (kind,vless) {
        (1,_)=>std::net::Ipv4Addr::from(s.read_u32().await?).to_string(),
        (3,true)|(4,false)=>std::net::Ipv6Addr::from(s.read_u128().await?).to_string(),
        (2,true)|(3,false)=>{
            let mut bytes=vec![0;s.read_u8().await? as usize];
            s.read_exact(&mut bytes).await?;
            require(!bytes.is_empty() && bytes.iter().all(|c| c.is_ascii_alphanumeric() || b".-_".contains(c)))?;
            String::from_utf8(bytes).map_err(|_| invalid())?
        }
        _=>return Err(invalid()),
    };
    let port=if vless {port} else {s.read_u16().await?};
    Ok(Target{host,port})
}
async fn http(s:&mut TcpStream)->io::Result<Target>{
    let mut header=vec![b'C'];
    while !header.ends_with(b"\r\n\r\n") {
        require(header.len()<8192)?;
        header.push(s.read_u8().await?);
    }
    let line=std::str::from_utf8(&header).map_err(|_| invalid())?.lines().next().ok_or_else(invalid)?;
    let mut parts=line.split_whitespace();
    require(parts.next()==Some("CONNECT"))?;
    let (name,port)=parts.next().and_then(|v| v.rsplit_once(':')).ok_or_else(invalid)?;
    require(matches!(parts.next(),Some("HTTP/1.1"|"HTTP/1.0")) && parts.next().is_none())?;
    let host=url::Host::parse(name).map_err(|_|invalid())?.to_string();
    Ok(Target{host:host.trim_matches(['[',']']).to_owned(),port:port.parse().map_err(|_|invalid())?})
}
async fn authenticate(s:&mut TcpStream,keys:&[Vec<u8>],len:usize)->io::Result<()>{
    let mut input=vec![0;len];
    s.read_exact(&mut input).await?;
    let mut found=0;
    for key in keys { found |= input.ct_eq(key).unwrap_u8(); }
    require(found==1)
}
async fn request(s:&mut TcpStream,auth:&Auth)->io::Result<(Target,&'static [u8])>{
    match auth {
        Auth::Vless(keys)=>{
            require(s.read_u8().await?==0)?;
            authenticate(s,keys,16).await?;
            require(s.read_u16().await?==1)?;
            Ok((target(s,true).await?, &[0,0]))
        }
        Auth::Trojan(keys)=>{
            authenticate(s,keys,56).await?;
            require(s.read_u16().await?==0x0d0a && s.read_u8().await?==1)?;
            let dest=target(s,false).await?;
            require(s.read_u16().await?==0x0d0a)?;
            Ok((dest,&[]))
        }
        _=>{
            let first=s.read_u8().await?;
            if first==b'C' && !matches!(auth,Auth::Socks) {
                return Ok((http(s).await?,b"HTTP/1.1 200 Connection Established\r\n\r\n"));
            }
            require(first==5 && !matches!(auth,Auth::Http))?;
            let mut methods=vec![0;s.read_u8().await? as usize];
            s.read_exact(&mut methods).await?;
            if !methods.contains(&0) {
                s.write_all(&[5,255]).await?;
                return Err(invalid());
            }
            s.write_all(&[5,0]).await?;
            require(s.read_u16().await?==0x0501 && s.read_u8().await?==0)?;
            Ok((target(s,false).await?,&[5,0,0,1,0,0,0,0,0,0]))
        }
    }
}

async fn dial(dest:Target,exit:Exit)->io::Result<TcpStream>{
    require(dest.port!=0)?;
    let proxy=match exit {
        Exit::Deny=>return Err(io::ErrorKind::PermissionDenied.into()),
        Exit::Direct=>return TcpStream::connect((dest.host.as_str(),dest.port)).await,
        Exit::Socks(addr)=>addr,
    };
    let mut s=TcpStream::connect(proxy).await?;
    s.write_all(&[5,1,0]).await?;
    require(s.read_u16().await?==0x0500)?;
    let mut req=vec![5,1,0];
    match dest.host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip))=>{req.push(1);req.extend(ip.octets());}
        Ok(IpAddr::V6(ip))=>{req.push(4);req.extend(ip.octets());}
        Err(_)=>{
            req.push(3);
            req.push(u8::try_from(dest.host.len()).map_err(|_|invalid())?);
            req.extend(dest.host.as_bytes());
        }
    }
    req.extend(dest.port.to_be_bytes());
    s.write_all(&req).await?;
    require(s.read_u16().await?==0x0500 && s.read_u8().await?==0)?;
    target(&mut s,false).await?;
    Ok(s)
}
async fn relay(mut client:TcpStream,listener:&Listener)->io::Result<()>{
    let mut remote=tokio::time::timeout(Duration::from_secs(15),async {
        let (dest,response)=request(&mut client,&listener.auth).await?;
        let remote=dial(dest,listener.exit).await?;
        client.write_all(response).await?;
        Ok::<_,io::Error>(remote)
    }).await??;
    copy_bidirectional(&mut client,&mut remote).await?;
    Ok(())
}
#[tokio::main(flavor="current_thread")]
async fn main()->io::Result<()> {
    let args:Vec<_>=std::env::args_os().skip(1).collect();
    let (test,path)=match args.as_slice(){
        [flag,path] if flag=="-c"=>(false,path),
        [run,flag,path] if run=="run" && flag=="-c"=>(false,path),
        [run,test,flag,path] if run=="run" && test=="-test" && flag=="-c"=>(true,path),
        _=>return Err(invalid()),
    };
    let cfg:Value=serde_json::from_reader(std::fs::File::open(path)?).map_err(|_|invalid())?;
    let listeners=configure(&cfg)?;
    if test {return Ok(())}
    let mut bound=Vec::new();
    for item in listeners {bound.push((TcpListener::bind(item.bind).await?,Arc::new(item)));}
    let slots=Arc::new(Semaphore::new(2048));
    let mut tasks=tokio::task::JoinSet::new();
    for (socket,listener) in bound {
        let slots=slots.clone();
        tasks.spawn(async move {
            loop {
                let (client,_)=socket.accept().await?;
                let Ok(permit)=slots.clone().try_acquire_owned() else {continue};
                let listener=listener.clone();
                tokio::spawn(async move {
                    let _permit=permit;
                    let _=relay(client,&listener).await;
                });
            }
            #[allow(unreachable_code)]
            Ok::<(),io::Error>(())
        });
    }
    tasks.join_next().await.ok_or_else(invalid)?.map_err(io::Error::other)?
}
