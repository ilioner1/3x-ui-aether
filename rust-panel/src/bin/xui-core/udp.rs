//! VLESS UDP framing with one connected socket per logical destination.
use super::*;
use tokio::net::UdpSocket;
const MAX:usize=65507;

pub struct Association {
    data:UdpSocket,
    control:Option<TcpStream>,
    header:Vec<u8>,
}
impl Association {
    pub async fn open(dest:Target,exit:Exit)->io::Result<Self>{
        require(dest.port!=0)?;
        let mut control=None;
        let mut header=Vec::new();
        let peer=match exit {
            Exit::Deny=>return Err(io::ErrorKind::PermissionDenied.into()),
            Exit::Direct|Exit::Public=>{
                let addrs:Vec<_>=tokio::net::lookup_host((dest.host.as_str(),dest.port)).await?.collect();
                if matches!(exit,Exit::Public){require(addrs.iter().all(|a|policy::public(a.ip())))?;}
                *addrs.first().ok_or_else(invalid)?
            }
            Exit::Socks(addr)=>{
                let mut s=TcpStream::connect(addr).await?;
                s.write_all(&[5,1,0]).await?;
                require(s.read_u16().await?==0x0500)?;
                s.write_all(&[5,3,0,1,0,0,0,0,0,0]).await?;
                require(s.read_u16().await?==0x0500&&s.read_u8().await?==0)?;
                let relay=target(&mut s,false).await?;
                let ip:IpAddr=relay.host.parse().map_err(|_|invalid())?;
                require((ip.is_unspecified()||ip==addr.ip())&&relay.port!=0)?;
                control=Some(s);
                header.extend_from_slice(&[0,0,0]);
                encode_target(&mut header,&dest)?;
                SocketAddr::new(addr.ip(),relay.port)
            }
        };
        let data=UdpSocket::bind(if peer.is_ipv4(){"0.0.0.0:0"}else{"[::]:0"}).await?;
        data.connect(peer).await?;
        Ok(Self{data,control,header})
    }
    pub async fn run(self,client:Channel,account:Option<(&Meter,&Arc<Account>)>,filter:bool)->io::Result<()>{
        let (mut rd,mut wr)=tokio::io::split(client);
        let Self{data,mut control,header}=self;
        let mut idle=Box::pin(tokio::time::sleep(Duration::from_secs(120)));
        let (activity,mut tick)=tokio::sync::mpsc::channel::<()>(1);
        let upload=async{
            let mut buf=vec![0u8;MAX];
            buf[..header.len()].copy_from_slice(&header);
            loop{
                let n=rd.read_u16().await? as usize;
                require(n>0&&n+header.len()<=MAX)?;
                let end=n+header.len();
                rd.read_exact(&mut buf[header.len()..end]).await?;
                if filter{require(!buf[header.len()..end].starts_with(b"\x13BitTorrent protocol"))?;}
                if let Some((m,u))=account{require(m.admit(u,true,n).await?==n)?;}
                require(data.send(&buf[..end]).await?==end)?;
                let _=activity.try_send(());
            }
        };
        let download=async{
            let mut buf=vec![0u8;65536];
            loop{
                let n=data.recv(&mut buf).await?;
                if n<=header.len()||!buf[..n].starts_with(&header){continue;}
                let size=n-header.len();
                if let Some((m,u))=account{require(m.admit(u,false,size).await?==size)?;}
                wr.write_u16(size as u16).await?;
                wr.write_all(&buf[header.len()..n]).await?;
                wr.flush().await?;
                let _=activity.try_send(());
            }
        };
        let monitor=async{
            if let Some(ref mut c)=control{let _=c.read_u8().await;return Err(invalid());}
            std::future::pending::<io::Result<()>>().await
        };
        tokio::pin!(upload,download,monitor);
        loop{
            tokio::select!{
                r=&mut upload=>return r,
                r=&mut download=>return r,
                r=&mut monitor=>return r,
                _=&mut idle=>return Err(io::ErrorKind::TimedOut.into()),
                _=tick.recv()=>idle.as_mut().reset(tokio::time::Instant::now()+Duration::from_secs(120)),
            }
        }
    }
}
