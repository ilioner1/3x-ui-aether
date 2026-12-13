use crate::{client_proxy_selector::ClientProxySelector,config::{create_server_configs,ResolvedConfig},resolver::{NativeResolver,Resolver},tcp::{tcp_handler::TcpServerHandler,tcp_server_handler_factory::create_tcp_server_handler}};
pub use crate::tcp::tcp_handler::TcpServerSetupResult as Session;
use std::{io,sync::Arc};
pub struct Handler(Box<dyn TcpServerHandler>);
impl Handler {
    pub fn parse(raw:&str)->io::Result<Self>{
        let mut cfg=create_server_configs(serde_yaml::from_str(raw).map_err(|_|io::ErrorKind::InvalidInput)?)?;
        let Some(ResolvedConfig::Server(server))=cfg.configs.pop() else {return Err(io::ErrorKind::InvalidInput.into())};
        let resolver:Arc<dyn Resolver>=Arc::new(NativeResolver::new());
        let selector=Arc::new(ClientProxySelector::new(vec![]));
        create_tcp_server_handler(server.protocol,&selector,&resolver,None).map(Self)
    }
    pub async fn accept(&self,s:tokio::net::TcpStream)->io::Result<Session>{
        self.0.setup_server_stream(Box::new(s)).await
    }
}
