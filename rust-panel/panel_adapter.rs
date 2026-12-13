use crate::{client_proxy_selector::ClientProxySelector,config::{create_server_configs,ResolvedConfig},resolver::{NativeResolver,Resolver},tcp::{tcp_handler::TcpServerHandler,tcp_server_handler_factory::create_tcp_server_handler}};
pub use crate::tcp::tcp_handler::TcpServerSetupResult as Session;
use std::{io,sync::Arc};
use crate::vmess::VmessTcpServerHandler;
use std::cell::Cell;
use subtle::ConstantTimeEq;

enum Accounts {
    Vless(Vec<[u8;16]>),
    Vmess(Vec<VmessTcpServerHandler>),
}
struct Selection {
    accounts: Arc<Accounts>,
    index: Cell<Option<usize>>,
}
tokio::task_local! {static REQUEST: Selection;}

pub(crate) fn uuid_matches(original:&[u8],candidate:&[u8])->bool{
    REQUEST.try_with(|request|{
        let Accounts::Vless(ids)=request.accounts.as_ref() else{return false;};
        let mut found=None;
        for (index,id) in ids.iter().enumerate(){
            if id.as_slice().ct_eq(candidate).unwrap_u8()==1 {found=Some(index);}
        }
        request.index.set(found);
        found.is_some()
    }).unwrap_or_else(|_|original.ct_eq(candidate).unwrap_u8()==1)
}

pub(crate) fn vmess_identity<T>(original:&VmessTcpServerHandler,check:impl Fn(&VmessTcpServerHandler)->Option<T>)->io::Result<T>{
    REQUEST.try_with(|request|{
        let Accounts::Vmess(keys)=request.accounts.as_ref() else{return None;};
        let mut result=None;
        for (i,k) in keys.iter().enumerate(){
            if let Some(value)=check(k){
                if result.is_some(){return None;}
                request.index.set(Some(i));
                result=Some(value);
            }
        }
        result
    }).unwrap_or_else(|_|check(original)).ok_or_else(||io::ErrorKind::PermissionDenied.into())
}

pub struct Handler(Box<dyn TcpServerHandler>,Arc<Accounts>);
impl Handler {
    pub fn parse(raw:&str,ids:Vec<[u8;16]>,vmess:bool)->io::Result<Self>{
        let mut cfg=create_server_configs(serde_yaml::from_str(raw).map_err(|_|io::ErrorKind::InvalidInput)?)?;
        let Some(ResolvedConfig::Server(server))=cfg.configs.pop() else {return Err(io::ErrorKind::InvalidInput.into())};
        let resolver:Arc<dyn Resolver>=Arc::new(NativeResolver::new());
        let selector=Arc::new(ClientProxySelector::new(vec![]));
        let mut keys=Vec::new();
        if vmess{
            for id in &ids {
                let hex=id.iter().map(|b|format!("{b:02x}")).collect::<String>();
                let uuid=format!("{}-{}-{}-{}-{}",&hex[..8],&hex[8..12],&hex[12..16],&hex[16..20],&hex[20..]);
                keys.push(VmessTcpServerHandler::new("any",&uuid,false,selector.clone(),resolver.clone())?);
            }
        }
        let accounts=if vmess{Accounts::Vmess(keys)}else{Accounts::Vless(ids)};
        Ok(Self(create_tcp_server_handler(server.protocol,&selector,&resolver,None)?,Arc::new(accounts)))
    }
    pub async fn accept(&self,s:tokio::net::TcpStream)->io::Result<(Session,usize)>{
        REQUEST.scope(Selection{accounts:self.1.clone(),index:Cell::new(None)},async{
            let session=self.0.setup_server_stream(Box::new(s)).await?;
            let index=REQUEST.with(|r|r.index.get()).ok_or(io::ErrorKind::PermissionDenied)?;
            Ok((session,index))
        }).await
    }
}
