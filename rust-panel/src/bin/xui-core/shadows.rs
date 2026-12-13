use super::*;
use shadowsocks::{
    config::{ReplayAttackPolicy, ServerConfig, ServerType},
    context::{Context, SharedContext},
    crypto::{v1::Cipher, CipherKind},
    relay::{socks5::Address, tcprelay::proxy_stream::ProxyServerStream},
};

pub struct Users {
    method: CipherKind,
    context: SharedContext,
    keys: Vec<Credential>,
}

impl Users {
    pub fn parse(settings: &Value, tag: &str, bind: SocketAddr) -> io::Result<Self> {
        fields(
            settings,
            &["method", "clients", "network", "password", "email"],
        )?;
        require(settings["network"].is_null() || settings["network"] == "tcp")?;
        let name = string(&settings["method"])?;
        require(matches!(
            name,
            "chacha20-ietf-poly1305" | "aes-128-gcm" | "aes-256-gcm"
        ))?;
        let method: CipherKind = name.parse().map_err(|_| invalid())?;
        let mut context = Context::new(ServerType::Server);
        context.set_replay_attack_policy(ReplayAttackPolicy::Reject);
        let mut users = Self {
            context: Arc::new(context),
            method,
            keys: vec![],
        };
        let clients = if let Some(value) = settings.get("clients") {
            require(settings["password"].is_null() || settings["password"] == "")?;
            list(value)?.as_slice()
        } else {
            std::slice::from_ref(settings)
        };
        require(clients.len() <= 512)?;
        for client in clients {
            if settings.get("clients").is_some() {
                fields(client, &["email", "level", "method", "password"])?;
            }
            require(client["method"].is_null() || client["method"] == name)?;
            let password = string(&client["password"])?;
            let server = ServerConfig::new(bind, password, method).map_err(|_| invalid())?;
            let key = server.key().to_vec();
            require(!users.keys.iter().any(|k| k.key == key))?;
            users.keys.push(Credential {
                key,
                account: Arc::new(Account {
                    inbound: tag.to_owned(),
                    email: client["email"].as_str().unwrap_or_default().to_owned(),
                    vless: false,
                    credential: sha2::Sha256::digest(password.as_bytes()).into(),
                }),
            });
        }
        Ok(users)
    }

    pub async fn accept(&self, mut stream: Channel) -> io::Result<(Channel, Target, Arc<Account>)> {
        let salt_len = self.method.salt_len();
        let mut prefix = vec![0; salt_len + 18];
        stream.read_exact(&mut prefix).await?;
        let (salt, encrypted_length) = prefix.split_at(salt_len);
        let user = self
            .keys
            .iter()
            .find(|user| {
                let mut block = [0u8; 18];
                block.copy_from_slice(encrypted_length);
                Cipher::new(self.method, &user.key, salt).decrypt_packet(&mut block)
            })
            .ok_or_else(invalid)?;
        let (reader, writer) = tokio::io::split(stream);
        let wire = tokio::io::join(std::io::Cursor::new(prefix).chain(reader), writer);
        let mut ss =
            ProxyServerStream::from_stream(self.context.clone(), wire, self.method, &user.key);
        let target = match ss.handshake().await? {
            Address::SocketAddress(a) => Target {
                host: a.ip().to_string(),
                port: a.port(),
            },
            Address::DomainNameAddress(host, port) => Target { host, port },
        };
        Ok((Box::new(ss), target, user.account.clone()))
    }
}
