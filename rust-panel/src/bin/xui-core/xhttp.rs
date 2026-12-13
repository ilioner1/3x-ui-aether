//! XHTTP session rendezvous shared by HTTP/1.1, HTTP/2 and HTTP/3.
//! Session IDs are scoped to the configured inbound, never to a connection.
use super::*;
use axum::{body::{Body,Bytes},http::{Request,Response,Method}};
use std::{collections::BTreeMap,sync::Mutex,convert::Infallible};
use tokio::{sync::mpsc,time::{Instant,timeout}};
use tokio_stream::wrappers::ReceiverStream;

type Output=mpsc::Sender<io::Result<Bytes>>;
enum Part { Stream(Body,Output), Packet(u64,Bytes,tokio::sync::OwnedSemaphorePermit) }
struct Entry{
    tx:mpsc::Sender<Part>,
    rx:Option<mpsc::Receiver<Part>>,
    created:Instant,
    stream:Option<bool>,
}
pub struct Config{
    base:String, mode:String,
    sessions:Mutex<HashMap<String,Entry>>,
    budget:Arc<Semaphore>,
}
impl Config{
    pub fn new(v:&Value)->io::Result<Self>{
        fields(v,&["path","mode","host"])?;
        let path=v.get("path").map(string).transpose()?.unwrap_or("/");
        require(path.starts_with('/')&&!path.contains(['?','#']))?;
        let mode=match v.get("mode"){Some(mode)=>mode.as_str().ok_or_else(invalid)?,None=>"auto"};
        require(v.get("host").is_none_or(Value::is_string))?;
        require(matches!(mode,""|"auto"|"stream-one"|"stream-up"|"packet-up"))?;
        Ok(Self{base:path.trim_end_matches('/').into(),mode:mode.into(),sessions:Mutex::new(HashMap::new()),budget:Arc::new(Semaphore::new(32*1024*1024))})
    }
    fn allows(&self,m:&str)->bool{matches!(self.mode.as_str(),""|"auto")||self.mode==m}
    fn join(&self,id:&str,stream:Option<bool>)->io::Result<(mpsc::Sender<Part>,Option<mpsc::Receiver<Part>>)>{
        let mut map=self.sessions.lock().map_err(|_|invalid())?;
        map.retain(|_,e|e.rx.is_none()||e.created.elapsed()<Duration::from_secs(15));
        require(map.len()<512||map.contains_key(id))?;
        let e=map.entry(id.into()).or_insert_with(||{
            let(tx,rx)=mpsc::channel(16);
            Entry{tx,rx:Some(rx),created:Instant::now(),stream:None}
        });
        let rx=if let Some(s)=stream{
            require(e.stream.is_none()||(!s&&e.stream==Some(false)))?;
            e.stream=stream;
            None
        }else{Some(e.rx.take().ok_or_else(invalid)?)};
        Ok((e.tx.clone(),rx))
    }
}
fn channel()->(Output,Body){
    let(tx,rx)=mpsc::channel(4);
    (tx,Body::from_stream(ReceiverStream::new(rx)))
}
fn response(code:u16,body:Body)->Response<Body>{
    Response::builder().status(code).header("cache-control","no-store")
      .header("content-type","text/event-stream").header("x-accel-buffering","no").body(body).unwrap()
}
async fn upload(mut rx:mpsc::Receiver<Part>,mut w:tokio::io::WriteHalf<tokio::io::DuplexStream>)->io::Result<()>{
    let mut pending=BTreeMap::new();
    let mut next=0u64;
    loop {
        let msg=timeout(Duration::from_secs(if pending.is_empty(){180}else{15}),rx.recv()).await?.ok_or_else(invalid)?;
        match msg {
            Part::Stream(body,_keep_open)=>{
                let mut data=body.into_data_stream();
                while let Some(chunk)=timeout(Duration::from_secs(180),data.next()).await?{
                    w.write_all(&chunk.map_err(io::Error::other)?).await?;
                }
                return w.shutdown().await;
            }
            Part::Packet(seq,bytes,space)=>{
                if seq<next{continue;}
                require(seq-next<64)?;
                pending.entry(seq).or_insert((bytes,space));
                while let Some((b,_space))=pending.remove(&next){
                    w.write_all(&b).await?;
                    next=next.checked_add(1).ok_or_else(invalid)?;
                }
            }
        }
    }
}
async fn session(l:Arc<Listener>,rx:mpsc::Receiver<Part>,out:Output)->io::Result<()>{
    let (bridge,inner)=tokio::io::duplex(65536);
    let(mut rd,wr)=tokio::io::split(bridge);
    let down=async{
        let mut buf=[0;16384];
        loop{
            let n=rd.read(&mut buf).await?;
            if n==0{return Ok::<(),io::Error>(());}
            out.send(Ok(Bytes::copy_from_slice(&buf[..n]))).await.map_err(|_|invalid())?;
        }
    };
    let up=async{upload(rx,wr).await?;std::future::pending::<io::Result<()>>().await};
    let pump=async{tokio::select!{r=down=>r,r=up=>r,_=out.closed()=>Err(invalid())}};
    let forward=relay(Box::new(inner),&l,Instant::now()+Duration::from_secs(15));
    tokio::try_join!(pump,forward)?;
    Ok(())
}
async fn serve(l:Arc<Listener>,req:Request<Body>)->io::Result<Response<Body>>{
    let x=l.transport.xhttp.as_ref().ok_or_else(invalid)?;
    if let Some(expected)=&l.transport.host{
        let host=req.uri().host().or_else(||req.headers().get("host")?.to_str().ok()?.split(':').next()).unwrap_or("");
        require(expected.eq_ignore_ascii_case(host))?;
    }
    let path=req.uri().path().strip_prefix(&x.base).ok_or_else(invalid)?;
    require(path.is_empty()||path.starts_with('/'))?;
    let mut tokens=path.trim_matches('/').split('/');
    let id=tokens.next().unwrap_or("").to_owned();
    let seq=tokens.next();
    require(tokens.next().is_none()&&id.len()<=128&&id.bytes().all(|b|b.is_ascii_alphanumeric()||b"-_".contains(&b)))?;
    let slot=l.stream_limit.clone().try_acquire_owned().map_err(|_|invalid())?;
    if req.method()==Method::POST&&!id.is_empty(){
        if let Some(seq)=seq{
            require(x.allows("packet-up"))?;
            let seq=seq.parse::<u64>().map_err(|_|invalid())?;
            let reserve=x.budget.clone().try_acquire_many_owned(1048576).map_err(|_|invalid())?;
            let bytes=timeout(Duration::from_secs(15),axum::body::to_bytes(req.into_body(),1048576)).await?.map_err(|_|invalid())?;
            require(!bytes.is_empty())?;
            let mut reserve=reserve;
            let space=reserve.split(bytes.len()).ok_or_else(invalid)?;
            drop(reserve);
            let(tx,_)=x.join(&id,Some(false))?;
            tx.try_send(Part::Packet(seq,bytes,space)).map_err(|_|invalid())?;
            return Ok(response(200,Body::empty()));
        }
        require(x.allows("stream-up"))?;
        let(tx,_)=x.join(&id,Some(true))?;
        let(hold,body)=channel();
        tx.try_send(Part::Stream(req.into_body(),hold)).map_err(|_|invalid())?;
        return Ok(response(200,body));
    }
    let rx=if id.is_empty(){
        require(req.method()==Method::POST&&x.allows("stream-one"))?;
        let(tx,rx)=mpsc::channel(1);
        tx.try_send(Part::Stream(req.into_body(),channel().0)).map_err(|_|invalid())?;
        rx
    }else{
        require(req.method()==Method::GET&&seq.is_none()&&x.mode!="stream-one")?;
        x.join(&id,None)?.1.ok_or_else(invalid)?
    };
    let (out,body)=channel();
    tokio::spawn(async move{
        let _slot=slot;
        let _=session(l.clone(),rx,out).await;
        if !id.is_empty(){
            if let Ok(mut map)=l.transport.xhttp.as_ref().unwrap().sessions.lock(){map.remove(&id);}
        }
    });
    Ok(response(200,body))
}
pub async fn tcp(client:Channel,l:Arc<Listener>)->io::Result<()>{
    let service=hyper::service::service_fn(move|req:Request<hyper::body::Incoming>|{
        let shared=l.clone();
        async move{Ok::<_,Infallible>(serve(shared,req.map(Body::new)).await.unwrap_or_else(|_|response(400,Body::empty())))}
    });
    let mut builder=hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    builder.http1().max_buf_size(32768).timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(Duration::from_secs(15));
    builder.http2().max_concurrent_streams(64).max_header_list_size(16384);
    builder.serve_connection(hyper_util::rt::TokioIo::new(client),service).await.map_err(|_|invalid())
}

pub async fn quic(endpoint:quinn::Endpoint,l:Arc<Listener>,slots:Arc<Semaphore>)->io::Result<()>{
    let mut tasks=tokio::task::JoinSet::new();
    while let Some(incoming)=endpoint.accept().await{
        while tasks.try_join_next().is_some(){}
        let Ok(permit)=slots.clone().try_acquire_owned() else{incoming.refuse();continue};
        let listener=l.clone();
        tasks.spawn(async move{
            let _permit=permit;
            let Ok(Ok(conn))=timeout(Duration::from_secs(10),incoming).await else{return};
            let Ok(mut server)=h3::server::Connection::new(h3_quinn::Connection::new(conn)).await else{return};
            let mut requests=tokio::task::JoinSet::new();
            while let Ok(Some(resolver))=server.accept().await{
                while requests.try_join_next().is_some(){}
                if requests.len()>=64{break;}
                let listener=listener.clone();
                requests.spawn(async move{
                    use bytes::Buf;
                    let Ok(Ok((req,stream)))=timeout(Duration::from_secs(15),resolver.resolve_request()).await else{return};
                    let(mut tx,mut rx)=stream.split();
                    let(sender,body)=channel();
                    let upload=async move{
                        while let Some(mut data)=rx.recv_data().await.map_err(|_|invalid())?{
                            let n=data.remaining();
                            if sender.send(Ok(data.copy_to_bytes(n))).await.is_err(){break;}
                        }
                        drop(sender);
                        Ok::<_,io::Error>(())
                    };
                    let download=async move{
                        let resp=serve(listener,req.map(|_|body)).await.unwrap_or_else(|_|response(400,Body::empty()));
                        let(parts,body)=resp.into_parts();
                        tx.send_response(Response::from_parts(parts,())).await.map_err(|_|invalid())?;
                        let mut data=body.into_data_stream();
                        while let Some(chunk)=data.next().await{
                            tx.send_data(chunk.map_err(|_|invalid())?).await.map_err(|_|invalid())?;
                        }
                        tx.finish().await.map_err(|_|invalid())
                    };
                    tokio::pin!(upload,download);
                    tokio::select!{
                        r=&mut upload=>{if r.is_ok(){let _=download.await;}},
                        _=&mut download=>{},
                    }
                });
            }
        });
    }
    Err(invalid())
}
pub async fn expire(l:Arc<Listener>)->io::Result<()>{
    let x=l.transport.xhttp.as_ref().ok_or_else(invalid)?;
    loop{
        tokio::time::sleep(Duration::from_secs(15)).await;
        x.sessions.lock().map_err(|_|invalid())?.retain(|_,e|e.rx.is_none()||e.created.elapsed()<Duration::from_secs(15));
    }
}
