//! VLESS Mux.Cool UDP subset. An association belongs to one authenticated
//! stream, session number and destination. Global IDs never cross accounts.
use super::*;
use tokio::{io::DuplexStream,sync::mpsc,time::timeout,task::JoinSet};

const IDLE:Duration=Duration::from_secs(120);
const MAX_FLOWS:usize=16;

struct Flow{
    pipe:tokio::io::WriteHalf<DuplexStream>,
    task:tokio::task::AbortHandle,
}
impl Drop for Flow{
    fn drop(&mut self){self.task.abort();}
}
type Reply=(u16,Arc<()>,Vec<u8>);

async fn receive(mut pipe:tokio::io::ReadHalf<DuplexStream>,sid:u16,epoch:Arc<()>,address:Vec<u8>,tx:mpsc::Sender<Reply>)->io::Result<()>{
    let mut prefix=Vec::new();
    prefix.extend_from_slice(&((address.len()+5) as u16).to_be_bytes());
    prefix.extend_from_slice(&sid.to_be_bytes());
    prefix.extend_from_slice(&[2,1,2]);
    prefix.extend_from_slice(&address);
    loop{
        let n=pipe.read_u16().await?;
        let mut frame=prefix.clone();
        frame.extend_from_slice(&n.to_be_bytes());
        let offset=frame.len();
        frame.resize(offset+n as usize,0);
        pipe.read_exact(&mut frame[offset..]).await?;
        tx.send((sid,epoch.clone(),frame)).await.map_err(|_|invalid())?;
    }
}
async fn parse(address:&[u8])->io::Result<(Target,usize)>{
    let mut reader=io::Cursor::new(address.to_vec());
    let dest=target(&mut reader,true).await?;
    require(dest.port!=0)?;
    Ok((dest,reader.position() as usize))
}
async fn frame(rd:&mut (impl AsyncRead+Unpin))->io::Result<(Vec<u8>,Vec<u8>)>{
    let len=rd.read_u16().await? as usize;
    require((4..=512).contains(&len))?;
    let mut meta=vec![0;len];
    rd.read_exact(&mut meta).await?;
    require(meta[3]&!3==0)?;
    let mut data=Vec::new();
    if meta[3]&1!=0{
        let n=rd.read_u16().await? as usize;
        require((1..=65507).contains(&n))?;
        data.resize(n,0);
        rd.read_exact(&mut data).await?;
    }
    Ok((meta,data))
}
pub async fn run(client:Channel,l:&Listener,user:Option<Arc<Account>>)->io::Result<()>{
    let(mut rd,mut wr)=tokio::io::split(client);
    let(tx,mut rx)=mpsc::channel::<Reply>(16);
    let mut workers=JoinSet::new();
    let mut flows:HashMap<(u16,Vec<u8>),Flow>=HashMap::new();
    let mut sessions:HashMap<u16,(Vec<u8>,Arc<()>)>=HashMap::new();
    loop{
        let incoming=timeout(IDLE,frame(&mut rd));
        tokio::pin!(incoming);
        let(meta,data)=loop{
            tokio::select!{
                result=&mut incoming=>break result??,
                Some((id,epoch,reply))=rx.recv()=>{
                    if sessions.get(&id).is_some_and(|(_,current)|Arc::ptr_eq(current,&epoch)){
                        timeout(IDLE,wr.write_all(&reply)).await??;
                    }
                }
                Some(_)=workers.join_next()=>{
                    flows.retain(|_,f|!f.task.is_finished());
                }
            }
        };
        let sid=u16::from_be_bytes([meta[0],meta[1]]);
        let status=meta[2];
        match status{
            1=>require(!sessions.contains_key(&sid)&&sessions.len()<MAX_FLOWS&&meta.len()>5)?,
            2=>require(sessions.contains_key(&sid))?,
            3=>{
                sessions.remove(&sid);
                flows.retain(|(id,_),_|*id!=sid);
                continue;
            }
            4=>continue,
            _=>return Err(invalid()),
        }
        require(meta[3]&2==0)?;
        let address=if meta.len()>4{
            require(meta[4]==2)?;
            let(_,n)=parse(&meta[5..]).await?;
            require(meta.len()==5+n||(status==1&&meta.len()==13+n))?;
            meta[5..5+n].to_vec()
        }else{sessions.get(&sid).ok_or_else(invalid)?.0.clone()};
        if status==1{sessions.insert(sid,(address.clone(),Arc::new(())));}
        if data.is_empty(){continue;}
        let key=(sid,address.clone());
        flows.retain(|_,f|!f.task.is_finished());
        if !flows.contains_key(&key){
            while workers.try_join_next().is_some(){}
            require(flows.len()<MAX_FLOWS&&workers.len()<MAX_FLOWS*2)?;
            let permit=l.stream_limit.clone().try_acquire_owned().map_err(|_|invalid())?;
            let(dest,_)=parse(&address).await?;
            let exit=checked_exit(l,&dest.host)?;
            let meter=l.meter.clone();
            let account=user.clone();
            let filter=l.deny_torrent;
            let epoch=sessions[&sid].1.clone();
            let(tx, (pipe,inner))=(tx.clone(),tokio::io::duplex(65537));
            let(read,send)=tokio::io::split(pipe);
            let task=workers.spawn(async move{
                let _permit=permit;
                let remote=timeout(Duration::from_secs(10),udp::Association::open(dest,exit)).await??;
                tokio::select!{
                    r=remote.run(Box::new(inner),meter.as_ref().zip(account.as_ref()),filter)=>r,
                    r=receive(read,sid,epoch,address,tx)=>r,
                }
            });
            flows.insert(key.clone(),Flow{pipe:send,task});
        }
        let pipe=&mut flows.get_mut(&key).ok_or_else(invalid)?.pipe;
        timeout(Duration::from_secs(10),async{
            pipe.write_u16(data.len() as u16).await?;
            pipe.write_all(&data).await
        }).await??;
    }
}
