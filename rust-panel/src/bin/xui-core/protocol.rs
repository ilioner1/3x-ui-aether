use super::*;
use serde_json::json;
use shoes::panel_adapter::{Handler,Session};

pub struct Protocol {
    handler: Option<Handler>,
    pub users: Vec<Arc<Account>>,
}
pub fn needed(i:&Value)->bool{
    i["protocol"]=="vmess" || i["streamSettings"]["security"]=="reality" ||
    i["settings"]["clients"].as_array().is_some_and(|a|a.iter().any(|c|c["flow"]=="xtls-rprx-vision"))
}
impl Protocol {
    pub fn new(i:&Value,bind:SocketAddr)->io::Result<Self>{
        let settings=&i["settings"];
        let stream=&i["streamSettings"];
        fields(settings,&["clients","decryption"])?;
        require(settings["decryption"].is_null()||settings["decryption"]=="none")?;
        if !stream.is_null(){fields(stream,&["network","security","tlsSettings","realitySettings","tcpSettings","rawSettings"])?;}
        require(matches!(stream["network"].as_str(),None|Some("tcp"|"raw")))?;
        for name in ["tcpSettings","rawSettings"] {
            if !stream[name].is_null(){
                fields(&stream[name],&["header"])?;
                require(stream[name]["header"].is_null()||stream[name]["header"]==json!({"type":"none"}))?;
            }
        }
        let protocol=string(&i["protocol"])?;
        require(matches!(protocol,"vless"|"vmess"))?;
        let clients=list(&settings["clients"])?;
        require(clients.len()<=if protocol=="vmess"{256}else{4096})?;
        let mut vision=false;
        let mut users=Vec::new();
        let mut ids=Vec::new();
        let mut unique=std::collections::HashSet::new();
        for c in clients {
            fields(c,&["id","email","flow","level","alterId","security"])?;
            require(c["alterId"].is_null()||c["alterId"]==0)?;
            require(c["security"].is_null()||c["security"]=="auto")?;
            let id=string(&c["id"])?;
            let key=*uuid::Uuid::parse_str(id).map_err(|_|invalid())?.as_bytes();
            require(unique.insert(key))?;
            ids.push(key);
            if !users.is_empty(){require(vision==(c["flow"]=="xtls-rprx-vision"))?;}
            vision=c["flow"]=="xtls-rprx-vision";
            require((vision&&protocol=="vless")||c["flow"].is_null()||c["flow"]=="")?;
            users.push(Arc::new(Account{inbound:string(&i["tag"])?.into(),email:c["email"].as_str().unwrap_or("").into(),
                credential:sha2::Sha256::digest(id.as_bytes()).into(),vless:true}));
        }
        let id=clients.first().and_then(|c|c["id"].as_str()).unwrap_or("00000000-0000-4000-a000-000000000000");
        let mut inner=json!({"type":protocol,"user_id":id,"udp_enabled":false});
        if protocol=="vmess"{inner["cipher"]="any".into();}
        let outer=match stream["security"].as_str().unwrap_or("none"){
            "none" if !vision && protocol=="vmess"=>inner,
            "tls"=>{
                let t=&stream["tlsSettings"];
                fields(t,&["certificates","alpn","serverName"])?;
                let certs=list(&t["certificates"])?;
                require(certs.len()==1)?;
                let cert=&certs[0];
                fields(cert,&["certificateFile","keyFile"])?;
                let mut target=json!({"vision":vision,"protocol":inner,
                   "cert":std::fs::read_to_string(string(&cert["certificateFile"])?)?,
                   "key":std::fs::read_to_string(string(&cert["keyFile"])?)?});
                if !t["alpn"].is_null(){target["alpn_protocols"]=t["alpn"].clone();}
                let name=t["serverName"].as_str().unwrap_or("");
                if name.is_empty(){json!({"type":"tls","default_tls_target":target})}
                else{json!({"type":"tls","tls_targets":{(name):target}})}
            }
            "reality"=>{
                let r=&stream["realitySettings"];
                fields(r,&["privateKey","serverNames","shortIds","target","dest","maxTimeDiff","show","xver","settings","minClientVer","maxClientVer"])?;
                require(r["xver"].is_null()||r["xver"]==0)?;
                for k in ["minClientVer","maxClientVer"] {require(r[k].is_null()||r[k]=="")?;}
                let dest=string(r.get("target").unwrap_or(&r["dest"]))?;
                let (hostname,port)=dest.rsplit_once(':').ok_or_else(invalid)?;
                require(!hostname.is_empty()&&hostname.parse::<IpAddr>().is_err()&&
                    hostname.bytes().all(|b|b.is_ascii_alphanumeric()||b".-".contains(&b))&&port.parse::<u16>().is_ok_and(|v|v!=0))?;
                require(r.get("dest").is_none()||r["dest"]==dest)?;
                let mut target=json!({"private_key":string(&r["privateKey"])?,"short_ids":list(&r["shortIds"])?,
                    "dest":dest,"vision":vision,"protocol":inner});
                if !r["maxTimeDiff"].is_null()&&r["maxTimeDiff"]!=0{target["max_time_diff"]=r["maxTimeDiff"].clone();}
                let mut names=serde_json::Map::new();
                for s in list(&r["serverNames"])?{require(names.insert(string(s)?.to_owned(),target.clone()).is_none())?;}
                require(!names.is_empty())?;
                json!({"type":"tls","reality_targets":names})
            }
            _=>return Err(invalid()),
        };
        let raw=json!([{"address":bind.to_string(),"protocol":outer}]).to_string();
        let h=Handler::parse(&raw,ids,protocol=="vmess").map_err(|e|{
            if std::env::var_os("XUI_DIAGNOSTIC").is_some(){eprintln!("Protocol setup: {:?}",e.kind());}
            invalid()
        })?;
        Ok(Self{handler:(!users.is_empty()).then_some(h),users})
    }

    pub async fn run(&self,s:TcpStream,l:&Listener,end:tokio::time::Instant)->io::Result<()>{
        let h=self.handler.as_ref().ok_or_else(invalid)?;
        let (session,index)=tokio::time::timeout_at(end,h.accept(s)).await??;
        let user=self.users.get(index).ok_or_else(invalid)?;
        let Session::TcpForward{remote_location,mut stream,connection_success_response,initial_remote_data,..}=session else{return Err(invalid());};
        let dest=Target{host:remote_location.address().to_string(),port:remote_location.port()};
        let meter=l.meter.as_ref().map(|m|(m,user));
        let mut remote=tokio::time::timeout_at(end,async{
            if let Some((m,u))=meter {m.admit(u,true,0).await?;}
            dial(dest,checked_exit(l,&remote_location.address().to_string())?).await
        }).await??;
        if let Some(response)=connection_success_response{stream.write_all(&response).await?;}
        stream.flush().await?;
        let (r,w)=tokio::io::split(stream);
        let (rr,rw)=remote.split();
        let head=std::io::Cursor::new(initial_remote_data.unwrap_or_default());
        tokio::try_join!(pump(head.chain(r),rw,meter,true,l.deny_torrent),pump(rr,w,meter,false,false))?;
        Ok(())
    }
}
