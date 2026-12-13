use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const FIRST_PORT: u16 = 20_000;
const PORT_COUNT: u32 = 40_000;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "PascalCase")]
struct Config {
    peer: String,
    scan: String,
    #[serde(rename = "IP")]
    ip: String,
    transport: String,
    noize: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    psiphon: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    psiphon_mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    region: String,
}

#[derive(Debug)]
pub struct Bridge {
    pub id: String,
    pub tag: String,
    pub port: u16,
    config: Config,
}

impl Bridge {
    pub fn address(&self) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, self.port))
    }

    pub fn startup_timeout(&self, standard: Duration) -> Duration {
        if self.config.psiphon {
            standard.saturating_add(Duration::from_secs(200))
        } else {
            standard
        }
    }

    fn launch(&self, root: &Path) -> (PathBuf, Vec<OsString>, String) {
        let config = &self.config;
        let dir = root.join(&self.id);
        let mut args: Vec<OsString> = [
            "--masque", "--peer", &config.peer, "--scan", &config.scan, "--ip", &config.ip,
            if config.transport == "h2" { "--h2" } else { "--h3" },
            "--noize", &config.noize, "--no-quick-reconnect", "--config",
        ].into_iter().map(OsString::from).collect();
        args.push(dir.join("identity.toml").into_os_string());
        let address = self.address().to_string();
        let bind = if config.psiphon {
            args.extend(["--psiphon", "--psiphon-bind", &address, "--psiphon-mode", &config.psiphon_mode]
                .into_iter().map(OsString::from));
            if !config.region.is_empty() {
                args.extend(["--psiphon-region", &config.region].into_iter().map(OsString::from));
            }
            "127.0.0.1:0".to_owned()
        } else {
            address
        };
        (dir, args, bind)
    }

    /// Opens the sidecar with the legacy identity directory and waits for SOCKS readiness.
    pub fn start(&self, binary: &Path, root: &Path, timeout: Duration) -> io::Result<RunningBridge> {
        let binary = binary.canonicalize()?;
        drop(TcpListener::bind(self.address())?);
        let mut directory = std::fs::DirBuilder::new();
        directory.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directory.mode(0o700);
        }
        directory.create(root)?;
        let (dir, args, bind) = self.launch(&root.canonicalize()?);
        directory.create(&dir)?;
        let mut log_options = std::fs::OpenOptions::new();
        log_options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            log_options.mode(0o600);
        }
        let log = log_options.open(dir.join("core.log"))?;
        let mut command = Command::new(binary);
        command.args(args).current_dir(dir).stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?)).stderr(Stdio::from(log));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().to_ascii_uppercase().starts_with("AETHER_") {
                command.env_remove(name);
            }
        }
        command.env("AETHER_SOCKS", bind);
        let mut running = RunningBridge(command.spawn()?);
        let started = Instant::now();
        while started.elapsed() < timeout {
            if running.0.try_wait()?.is_some() {
                return Err(io::Error::other("Aether exited before SOCKS readiness"));
            }
            if socks_ready(self.address()) && running.0.try_wait()?.is_none() {
                return Ok(running);
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "Aether SOCKS startup timed out"))
    }
}

pub struct RunningBridge(Child);

impl RunningBridge {
    pub fn is_running(&mut self) -> io::Result<bool> {
        Ok(self.0.try_wait()?.is_none())
    }
}

impl Drop for RunningBridge {
    fn drop(&mut self) {
        #[cfg(unix)]
        if matches!(self.0.try_wait(), Ok(None))
            && nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(self.0.id() as i32),
                nix::sys::signal::Signal::SIGINT,
            ).is_ok()
        {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                match self.0.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                    Err(_) => break,
                }
            }
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn socks_ready(address: SocketAddr) -> bool {
    let timeout = Duration::from_millis(200);
    let Ok(mut stream) = TcpStream::connect_timeout(&address, timeout) else {
        return false;
    };
    let mut reply = [0; 2];
    stream.set_read_timeout(Some(timeout)).is_ok()
        && stream.set_write_timeout(Some(timeout)).is_ok()
        && stream.write_all(&[5, 1, 0]).is_ok()
        && stream.read_exact(&mut reply).is_ok()
        && reply == [5, 0]
}

fn parse_uri(raw: &str) -> io::Result<Config> {
    let raw = raw.trim().split('#').next().unwrap_or_default();
    let raw = raw.strip_prefix("aether://").ok_or_else(|| invalid("Expected an Aether link"))?;
    let (peer, query) = raw.split_once('?').unwrap_or((raw, ""));
    let peer: SocketAddr = peer.parse().map_err(|_| invalid("Invalid Aether endpoint"))?;
    if peer.port() == 0 || !public_address(peer.ip())
        || matches!(peer, SocketAddr::V6(peer) if peer.scope_id() != 0)
    {
        return Err(invalid("Aether endpoint must be a public IP and port"));
    }
    let mut config = Config {
        peer: peer.to_string(), scan: "balanced".into(), ip: "v4".into(),
        transport: "h3".into(), noize: "firewall".into(), psiphon: false,
        psiphon_mode: String::new(), region: String::new(),
    };
    let mut seen = BTreeSet::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let value = value.as_ref();
        if !seen.insert(key.clone()) {
            return Err(invalid("Repeated Aether option"));
        }
        match (key.as_ref(), value) {
            ("protocol", "masque") => {}
            ("scan", "turbo" | "balanced" | "thorough" | "stealth" | "ironclad") => config.scan = value.into(),
            ("ip", "v4" | "v6" | "both") => config.ip = value.into(),
            ("transport", "h2" | "h3") => config.transport = value.into(),
            ("noize", "off" | "light" | "firewall" | "balanced" | "gfw" | "aggressive") => config.noize = value.into(),
            ("psiphon", "chain") => config.psiphon = true,
            ("psiphon_mode", "auto" | "cdn" | "direct") => config.psiphon_mode = value.into(),
            ("region", region) if region.len() == 2 && region.bytes().all(|b| b.is_ascii_alphabetic()) => {
                config.region = region.to_ascii_uppercase();
            }
            _ => return Err(invalid("Unsupported Aether option")),
        }
    }
    if config.psiphon && config.psiphon_mode.is_empty() {
        config.psiphon_mode = "auto".into();
    }
    if !config.psiphon && (!config.psiphon_mode.is_empty() || !config.region.is_empty()) {
        return Err(invalid("Psiphon mode and region require the Psiphon chain"));
    }
    Ok(config)
}

fn public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !(ip.is_unspecified() || ip.is_private() || ip.is_loopback()
            || ip.is_link_local() || ip.is_broadcast() || ip.is_multicast()),
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or_else(
            || !(ip.is_unspecified() || ip.is_loopback() || ip.is_multicast()
                || ip.is_unique_local() || ip.is_unicast_link_local()),
            |mapped| public_address(mapped.into()),
        ),
    }
}

pub fn render(
    outbounds: &mut [Value],
    namespace: &str,
    retained: &BTreeMap<String, u16>,
    reserved: &BTreeSet<u16>,
    available: impl Fn(u16) -> bool,
) -> io::Result<Vec<Bridge>> {
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Fingerprint<'a> {
        tag: &'a str,
        config: &'a Config,
    }
    let mut ports = reserved.clone();
    ports.extend(retained.values().copied());
    let mut tags = BTreeSet::new();
    let mut bridges = Vec::new();
    for (index, outbound) in outbounds.iter().enumerate() {
        if !outbound["protocol"].as_str().is_some_and(|p| p.eq_ignore_ascii_case("aether")) {
            continue;
        }
        let fields = outbound.as_object().ok_or_else(|| invalid("Invalid Aether outbound"))?;
        if fields.iter().any(|(key, value)| {
            !matches!(key.as_str(), "protocol" | "tag" | "settings") && !value.is_null()
        }) {
            return Err(invalid("Unsupported Aether outbound field"));
        }
        let tag = outbound["tag"].as_str().filter(|tag| !tag.trim().is_empty())
            .ok_or_else(|| invalid("Aether outbound tag is required"))?;
        if !tags.insert(tag) {
            return Err(invalid("Duplicate Aether outbound tag"));
        }
        let uri = outbound["settings"]["uri"].as_str()
            .ok_or_else(|| invalid("Aether outbound link is required"))?;
        let config = parse_uri(uri)?;
        let fingerprint = serde_json::to_string(&Fingerprint { tag, config: &config })
            .map_err(io::Error::other)?
            .replace('&', "\\u0026").replace('<', "\\u003c").replace('>', "\\u003e")
            .replace('\u{2028}', "\\u2028").replace('\u{2029}', "\\u2029");
        let mut hash = Sha256::new();
        hash.update(namespace);
        hash.update([0]);
        hash.update(fingerprint);
        let sum = hash.finalize();
        let id = format!("{sum:x}");
        let port = if let Some(port) = retained.get(&id).copied() {
            port
        } else {
            let offset = u32::from_be_bytes([sum[0], sum[1], sum[2], sum[3]]) % PORT_COUNT;
            let port = (0..PORT_COUNT).map(|i| FIRST_PORT + ((offset + i) % PORT_COUNT) as u16)
                .find(|port| !ports.contains(port) && available(*port))
                .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "No available Aether bridge port"))?;
            ports.insert(port);
            port
        };
        bridges.push((index, Bridge { id, tag: tag.into(), port, config }));
    }
    for (index, bridge) in &bridges {
        outbounds[*index] = json!({
            "tag": bridge.tag,
            "protocol": "socks",
            "settings": {"servers": [{"address": "127.0.0.1", "port": bridge.port}]},
        });
    }
    Ok(bridges.into_iter().map(|(_, bridge)| bridge).collect())
}

pub fn block_unavailable(outbounds: &mut [Value], failed_tags: &BTreeSet<String>) {
    for outbound in outbounds {
        if let Some(tag) = outbound["tag"].as_str().filter(|tag| failed_tags.contains(*tag)) {
            *outbound = json!({"tag": tag, "protocol": "blackhole"});
        }
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outbound(tag: &str, query: &str) -> Value {
        json!({
            "protocol": "aether", "tag": tag, "settings": {
                "uri": format!("aether://162.159.199.111:1701?{query}")
            }
        })
    }

    #[test]
    fn existing_psiphon_outbound_retains_its_legacy_identity_and_tag() {
        let mut outbounds = [outbound(
            "existing",
            "protocol=masque&scan=thorough&ip=v4&transport=h2&psiphon=chain&region=in",
        ), json!({"tag":"other","protocol":"freedom"})];
        let bridges = render(&mut outbounds, "live", &BTreeMap::new(), &BTreeSet::new(), |_| true)
            .unwrap();
        let bridge = &bridges[0];
        assert_eq!(bridge.id, "c0bedcd72a707b3f9f2d9e7e90566015e7e8aa78a239f4308d1df3c319870d20");
        assert_eq!(bridge.port, 33_847);
        assert_eq!(bridge.startup_timeout(Duration::from_secs(10)), Duration::from_secs(210));
        let (_, args, bind) = bridge.launch(Path::new("aether"));
        assert_eq!(bind, "127.0.0.1:0");
        assert_eq!(args[13..], [
            "--psiphon", "--psiphon-bind", "127.0.0.1:33847", "--psiphon-mode",
            "auto", "--psiphon-region", "IN",
        ].map(OsString::from));
        assert_eq!(outbounds[0]["protocol"], "socks");
        assert_eq!(outbounds[0]["tag"], "existing");
        assert_eq!(outbounds[1]["protocol"], "freedom");
        block_unavailable(&mut outbounds, &BTreeSet::from(["existing".into()]));
        assert_eq!(outbounds[0], json!({"tag":"existing","protocol":"blackhole"}));
        assert_eq!(outbounds[1]["protocol"], "freedom");
    }

    #[test]
    fn invalid_outbound_keeps_the_input_unchanged() {
        for query in ["region=IN", "psiphon=chain&region=IN&region=DE", "config=/tmp/config"] {
            let mut outbounds = [outbound("valid", "protocol=masque"), outbound("invalid", query)];
            let original = outbounds.clone();
            assert!(render(&mut outbounds, "live", &BTreeMap::new(), &BTreeSet::new(), |_| true).is_err());
            assert_eq!(outbounds, original);
        }
    }
}

