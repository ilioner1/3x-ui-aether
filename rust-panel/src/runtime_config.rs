use std::{error::Error, io, path::Path};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::xray_settings::{default_template, parse_template};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub fn from_sqlite(path: &Path) -> Result<Value> {
    load_database(path,false)
}

pub fn for_metered_runtime(path:&Path)->Result<Value>{
    load_database(path,true)
}

fn load_database(path:&Path,metered:bool)->Result<Value>{
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(std::time::Duration::from_secs(2))?;
    let tx = db.transaction()?;
    if !metered && tx.query_row("SELECT EXISTS(SELECT 1 FROM delegated_clients)",[],|row|row.get::<_,bool>(0))?{
        return Err(unsupported("Delegated billing requires serve-native"));
    }
    let config = render_now(&tx)?;
    tx.commit()?;
    Ok(config)
}

fn unsupported(detail: &'static str) -> Box<dyn Error> {
    io::Error::new(io::ErrorKind::Unsupported, detail).into()
}

fn object(raw: &str) -> Result<Map<String, Value>> {
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    Ok(serde_json::from_str(raw)?)
}

fn setting(db: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    db.query_row("SELECT value FROM settings WHERE key = ?1 ORDER BY id LIMIT 1", [key],
        |row| row.get(0)).optional()
}

pub(crate) fn render_now(db: &Connection) -> Result<Value> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    render(db, i64::try_from(now.as_millis())?)
}

fn render(db: &Connection, now_ms: i64) -> Result<Value> {
    let mut config = match setting(db, "xrayTemplateConfig")? {
        Some(raw) => parse_template(&raw)?,
        None => default_template()?,
    };
    if setting(db, "panelOutbound")?.is_some_and(|tag| !tag.trim().is_empty()) {
        return Err(unsupported("Panel egress needs the legacy Xray renderer"));
    }
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbound_subscriptions WHERE enabled = 1)
             OR EXISTS(SELECT 1 FROM inbound_fallbacks)
             OR EXISTS(SELECT 1 FROM nodes)",
        [], |row| row.get::<_, bool>(0),
    )? {
        return Err(unsupported("This database uses managed peers, fallbacks, external outbounds or external state"));
    }
    if config["outbounds"].as_array().into_iter().flatten().any(|outbound|
        outbound["protocol"] == "amneziawg") {
        return Err(unsupported("AmneziaWG egress requires the legacy Xray renderer"));
    }
    prepare_template(&mut config)?;

    let mut statement = db.prepare(
        "SELECT id, COALESCE(listen, ''), COALESCE(port, 0), protocol, tag,
                COALESCE(settings, ''), COALESCE(stream_settings, ''), COALESCE(sniffing, ''),
                COALESCE(disable_flow, 0)
         FROM inbounds WHERE enable = 1 AND node_id IS NULL ORDER BY id",
    )?;
    let mut rows = statement.query([])?;
    if config["inbounds"].is_null() {
        config["inbounds"] = json!([]);
    }
    let inbounds = config["inbounds"].as_array_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Template inbounds must be an array"))?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let listen: String = row.get(1)?;
        let port: i64 = row.get(2)?;
        let protocol: String = row.get(3)?;
        let tag: String = row.get(4)?;
        let mut settings = object(&row.get::<_, String>(5)?)?;
        let raw_stream: String = row.get(6)?;
        let raw_sniffing: String = row.get(7)?;
        let disable_flow: bool = row.get(8)?;
        let mut stream = object(&raw_stream)?;
        let network = stream.get("network").and_then(Value::as_str).unwrap_or_default();
        let security = stream.get("security").and_then(Value::as_str).unwrap_or_default();
        if network == "xdrive" || stream.contains_key("finalmask") {
            return Err(unsupported("An enabled inbound uses an unported transport or final mask"));
        }
        let encrypted_vless = protocol == "vless" && ["encryption", "decryption"].iter()
            .filter_map(|field| settings.get(*field).and_then(Value::as_str))
            .any(|value| !matches!(value, "" | "none"));
        let flow_allowed = !disable_flow && (encrypted_vless ||
            (network == "tcp" && matches!(security, "tls" | "reality") &&
             matches!(protocol.as_str(), "vless" | "trojan")));
        let mut clients = match protocol.as_str() {
            "vless" | "vmess" | "trojan" | "masque" | "shadowsocks" | "hysteria" => {
                render_clients(db, id, now_ms, &protocol, flow_allowed)?
            }
            "http" | "mixed" | "tunnel" | "tun" => Vec::new(),
            _ => return Err(unsupported("An enabled inbound uses an unported protocol")),
        };
        match protocol.as_str() {
            "vless" => { settings.remove("encryption"); }
            "shadowsocks" => normalize_shadowsocks(&mut settings, &mut clients)?,
            "hysteria" => {
                settings.insert("version".into(), 2.into());
                if let Some(transport) = stream.get_mut("hysteriaSettings").and_then(Value::as_object_mut) {
                    transport.insert("version".into(), 2.into());
                }
            }
            _ => {}
        }
        if settings.contains_key("clients") || !clients.is_empty() {
            settings.insert("clients".into(), Value::Array(clients));
        }
        stream.remove("externalProxy");
        for key in ["tlsSettings", "realitySettings"] {
            if let Some(tls) = stream.get_mut(key).and_then(Value::as_object_mut) {
                tls.remove("settings");
            }
        }
        if let Some(xhttp) = stream.get_mut("xhttpSettings").and_then(Value::as_object_mut) {
            for field in ["xmux", "downloadSettings", "scMinPostsIntervalMs", "uplinkChunkSize", "noGRPCHeader"] {
                xhttp.remove(field);
            }
            for (legacy, current) in [("sessionPlacement", "sessionIDPlacement"), ("sessionKey", "sessionIDKey")] {
                if let Some(value) = xhttp.remove(legacy) {
                    xhttp.entry(current).or_insert(value);
                }
            }
        }
        let listen = if listen.is_empty() { "0.0.0.0" } else { &listen };
        if inbounds.iter().any(|inbound| inbound["tag"].as_str() == Some(tag.as_str())) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Duplicate generated inbound tag").into());
        }
        let mut inbound = json!({
            "listen": listen, "port": port, "protocol": protocol, "settings": settings, "tag": tag,
        });
        if !raw_stream.trim().is_empty() {
            inbound["streamSettings"] = Value::Object(stream);
        }
        if !raw_sniffing.trim().is_empty() {
            inbound["sniffing"] = Value::Object(object(&raw_sniffing)?);
        }
        inbounds.push(inbound);
    }
    Ok(config)
}

fn render_clients(db: &Connection, inbound: i64, now: i64, protocol: &str, flow_allowed: bool) -> Result<Vec<Value>> {
    let mut statement = db.prepare(
        "SELECT c.email, COALESCE(c.uuid,''), COALESCE(c.password,''), COALESCE(c.reverse,''),
                COALESCE(ci.flow_override,''), COALESCE(c.auth,'')
         FROM client_inbounds AS ci JOIN clients AS c ON c.id=ci.client_id
         LEFT JOIN client_traffics AS t ON t.email=c.email
         WHERE ci.inbound_id=?1 AND c.enable=1 AND COALESCE(t.enable,1)=1
           AND (COALESCE(c.expiry_time,0)<=0 OR c.expiry_time>?2)
           AND (COALESCE(t.expiry_time,0)<=0 OR t.expiry_time>?2)
           AND (COALESCE(c.total_gb,0)<=0 OR c.total_gb>COALESCE(t.up,0)+COALESCE(t.down,0))
           AND (COALESCE(t.total,0)<=0 OR t.total>COALESCE(t.up,0)+COALESCE(t.down,0))
           AND NOT EXISTS (
               SELECT g.email FROM client_global_traffics AS g WHERE g.email=c.email AND g.updated_at>=?3
                 GROUP BY g.email
                 HAVING (COALESCE(c.total_gb,0)>0 AND c.total_gb<=MAX(COALESCE(t.up,0),COALESCE(MAX(g.up),0))+MAX(COALESCE(t.down,0),COALESCE(MAX(g.down),0)))
                     OR (COALESCE(t.total,0)>0 AND t.total<=MAX(COALESCE(t.up,0),COALESCE(MAX(g.up),0))+MAX(COALESCE(t.down,0),COALESCE(MAX(g.down),0)))
           )
         ORDER BY c.id",
    )?;
    let mut rows = statement.query((inbound, now, now.saturating_sub(24 * 60 * 60 * 1000)))?;
    let mut clients = Vec::new();
    while let Some(row) = rows.next()? {
        let email: String = row.get(0)?;
        let mut client = json!({"email": email});
        let (column, field) = match protocol {
            "vless" | "vmess" => (1, "id"),
            "masque" => (2, "pass"),
            "hysteria" => (5, "auth"),
            _ => (2, "password"),
        };
        let key: String = row.get(column)?;
        if !key.is_empty() {
            client[field] = key.into();
        }
        if flow_allowed {
            let flow: String = row.get(4)?;
            if !flow.is_empty() {
                client["flow"] = if flow == "xtls-rprx-vision-udp443" {
                    "xtls-rprx-vision".into()
                } else {
                    flow.into()
                };
            }
        }
        if protocol == "vless" {
            let reverse: String = row.get(3)?;
            if !reverse.trim().is_empty() {
                client["reverse"] = Value::Object(object(&reverse)?);
            }
        }
        clients.push(client);
    }
    Ok(clients)
}

fn normalize_shadowsocks(settings: &mut Map<String, Value>, clients: &mut [Value]) -> Result<()> {
    let method = settings.get("method").and_then(Value::as_str).unwrap_or_default();
    if method.starts_with("2022-blake3-") {
        let has_users = !settings.contains_key("clients") && settings.get("users").and_then(Value::as_array)
            .is_some_and(|users| !users.is_empty());
        if clients.is_empty() && !has_users {
            return Err(unsupported("Shadowsocks 2022 requires a locked placeholder peer when all clients are disabled"));
        }
        return Ok(());
    }
    let method = if matches!(method, "none" | "plain") {
        settings.insert("method".into(), "chacha20-ietf-poly1305".into());
        "chacha20-ietf-poly1305".to_owned()
    } else {
        method.to_owned()
    };
    if !method.is_empty() {
        for client in clients {
            client["method"] = method.clone().into();
        }
    }
    Ok(())
}

fn prepare_template(config: &mut Value) -> Result<()> {
    for section in ["routing", "dns"] {
        if config[section].get("script").is_some() {
            return Err(unsupported("Scripted routing or DNS requires the legacy renderer"));
        }
    }
    if let Some(api) = config.get_mut("api").and_then(Value::as_object_mut) {
        let services = api.entry("services").or_insert_with(|| json!([]));
        let services = services.as_array_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "API services must be an array"))?;
        for service in ["HandlerService", "StatsService", "RoutingService"] {
            if !services.iter().any(|value| value == service) {
                services.push(service.into());
            }
        }
    }
    if let Some(policy) = config.get_mut("policy").and_then(Value::as_object_mut) {
        let levels = policy.entry("levels").or_insert_with(|| json!({}));
        let levels = levels.as_object_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Policy levels must be an object"))?;
        levels.entry("0").or_insert_with(|| json!({}));
        for level in levels.values_mut().filter_map(Value::as_object_mut) {
            level.insert("statsUserOnline".into(), true.into());
        }
    }
    let api_tag = config["api"]["tag"].as_str().unwrap_or("api").to_owned();
    if let Some(routing) = config.get_mut("routing").and_then(Value::as_object_mut) {
        if let Some(rules) = routing.get_mut("rules").and_then(Value::as_array_mut) {
            rules.retain_mut(|rule| {
                let api = rule["outboundTag"].as_str() == Some(api_tag.as_str()) && rule["inboundTag"].as_array()
                    .is_some_and(|tags| tags.iter().any(|tag| tag.as_str() == Some(api_tag.as_str())));
                let Some(rule) = rule.as_object_mut() else { return true; };
                rule.remove("comment");
                rule.remove("enabled").and_then(|enabled| enabled.as_bool()) != Some(false) || api
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_shadowsocks_method_is_updated_and_unregistered_2022_is_rejected() {
        let mut settings = object(r#"{"method":"none","clients":[]}"#).unwrap();
        let mut users = vec![json!({"email":"existing","password":"old"})];
        normalize_shadowsocks(&mut settings, &mut users).unwrap();
        assert_eq!(settings["method"], "chacha20-ietf-poly1305");
        assert_eq!(users[0]["method"], "chacha20-ietf-poly1305");

        let mut settings = object(r#"{"method":"2022-blake3-aes-128-gcm","clients":[]}"#).unwrap();
        assert!(normalize_shadowsocks(&mut settings, &mut []).is_err());
        normalize_shadowsocks(&mut settings, &mut users).unwrap();
    }
}
