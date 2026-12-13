use std::{collections::BTreeMap, path::Path};

use axum::{
    extract::{Path as RoutePath, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use data_encoding::BASE64;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone)]
struct SubscriptionState {
    database: std::path::PathBuf,
    host: String,
}

type Result<T> = std::result::Result<T, StatusCode>;

pub fn preview(database: &Path, public_host: &str) -> std::result::Result<Router, Box<dyn std::error::Error>> {
    let host = url::Host::parse(public_host)?.to_string();
    if host.is_empty() || host.bytes().any(|b| b.is_ascii_whitespace() || b == b'%') {
        return Err("Invalid share host".into());
    }
    let database = database.canonicalize()?;
    let db = open(&database)?;
    let path = setting(&db, "subPath")?.unwrap_or_else(|| "/sub/".into());
    let prefix = path.trim_matches('/');
    if prefix.is_empty() || prefix.split('/').any(|part| {
        part.is_empty() || matches!(part, "." | "..")
            || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b))
    }) {
        return Err("Invalid legacy subscription path".into());
    }
    Ok(Router::new().route(&format!("/{prefix}/{{id}}"), get(raw_subscription))
        .with_state(SubscriptionState { database, host }))
}

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(std::time::Duration::from_secs(2))?;
    Ok(db)
}

fn setting(db: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    db.query_row("SELECT value FROM settings WHERE key=?1 ORDER BY id LIMIT 1", [key],
        |row| row.get(0)).optional()
}

fn internal(_: impl std::fmt::Display) -> StatusCode {
    StatusCode::INTERNAL_SERVER_ERROR
}

#[derive(serde::Deserialize, Clone, Copy, Default, PartialEq)]
#[serde(rename_all="lowercase")]
enum Format { #[default] Raw, Json, Clash }
#[derive(serde::Deserialize)]
struct Options { #[serde(default)] format: Format }

fn structured(format:Format, link:&str, name:&str, credential:&str, host:&str, port:u16)->Result<Value> {
    use serde_json::json;
    let bad=StatusCode::NOT_IMPLEMENTED;
    let uri=url::Url::parse(link).map_err(|_|bad)?;
    let protocol=uri.scheme();
    if !matches!(protocol,"vless"|"trojan"){return Err(bad);}
    let fields:BTreeMap<_,_>=uri.query_pairs().into_owned().collect();
    if fields.keys().any(|k|!matches!(k.as_str(),"security"|"type"|"encryption"|"sni"|"fp"|"alpn"|"path"|"host"|"serviceName"|"mode"|"authority"|"pbk"|"sid"|"spx"|"support-x25519mlkem768"|"flow")){return Err(bad);}
    let get=|key:&str|fields.get(key).map(String::as_str).unwrap_or("");
    if !matches!(get("encryption"),""|"none")||!matches!(get("security"),"none"|"tls"|"reality"){return Err(bad);}
    let reality=get("security")=="reality";
    let tls=get("security")=="tls";
    let vision=get("flow")=="xtls-rprx-vision";
    if (reality&&(get("pbk").is_empty()||get("sni").is_empty()))||
        (!get("flow").is_empty()&&(!vision||protocol!="vless"||(!tls&&!reality)||get("type")!="tcp")){return Err(bad);}
    let network=get("type");
    let host=host.trim_start_matches('[').trim_end_matches(']');
    let sni=if get("sni").is_empty(){host}else{get("sni")};
    let alpn:Vec<_>=get("alpn").split(',').filter(|s|!s.is_empty()).collect();
    if format==Format::Clash {
        if protocol=="trojan"&&!tls&&!reality{return Err(bad);}
        let mut item=json!({"name":name,"type":protocol,"server":host,"port":port,"network":network,"udp":false});
        if protocol=="vless"{item["uuid"]=json!(credential);item["tls"]=json!(tls||reality);}
        else{item["password"]=json!(credential);}
        if reality{
            item["reality-opts"]=json!({"public-key":get("pbk"),"short-id":get("sid")});
            item["client-fingerprint"]=json!("chrome");
        }
        if vision{item["flow"]=json!(get("flow"));}
        if tls||reality {
            item[if protocol=="trojan"{"sni"}else{"servername"}]=json!(sni);
            if !alpn.is_empty(){item["alpn"]=json!(alpn);}
            if !get("fp").is_empty(){item["client-fingerprint"]=json!(get("fp"));}
        }
        match network {
            "tcp"=>{},
            "ws"=>{item["ws-opts"]=json!({"path":get("path")});
              if !get("host").is_empty(){item["ws-opts"]["headers"]=json!({"Host":get("host")});}},
            "grpc" if get("mode").is_empty()&&get("authority").is_empty()=>item["grpc-opts"]=json!({"grpc-service-name":get("serviceName")}),
            _=>return Err(bad),
        }
        return Ok(item);
    }
    let mut transport=json!({"network":network,"security":get("security")});
    if reality{
        transport["realitySettings"]=json!({"serverName":sni,"publicKey":get("pbk"),"shortId":get("sid"),
            "spiderX":get("spx"),"fingerprint":if get("fp").is_empty(){"chrome"}else{get("fp")}});
    }
    if tls{
        transport["tlsSettings"]=json!({"serverName":sni});
        if !alpn.is_empty(){transport["tlsSettings"]["alpn"]=json!(alpn);}
        if !get("fp").is_empty(){transport["tlsSettings"]["fingerprint"]=json!(get("fp"));}
    }
    match network {
        "tcp"=>{},
        "xhttp"=>transport["xhttpSettings"]=json!({"mode":get("mode"),"host":get("host"),"path":get("path")}),
        "ws"|"httpupgrade"=>transport[format!("{network}Settings")]=json!({"path":get("path"),"host":get("host")}),
        "grpc"=>transport["grpcSettings"]=json!({"serviceName":get("serviceName"),"authority":get("authority"),"multiMode":get("mode")=="multi"}),
        _=>return Err(bad),
    }
    let mut settings=if protocol=="vless"{
        json!({"vnext":[{"address":host,"port":port,"users":[{"id":credential,"encryption":"none"}]}]})
    }else{json!({"servers":[{"address":host,"port":port,"password":credential}]})};
    if vision{settings["vnext"][0]["users"][0]["flow"]=json!(get("flow"));}
    Ok(json!({"remarks":name,"outbounds":[{"tag":"proxy","protocol":protocol,"settings":settings,"streamSettings":transport}]}))
}

async fn raw_subscription(
    axum::extract::Query(options): axum::extract::Query<Options>,
    State(state): State<SubscriptionState>, RoutePath(id): RoutePath<String>,
) -> Result<Response> {
    if id.trim().is_empty() || id.len() > 512 {
        return Err(StatusCode::NOT_FOUND);
    }
    let (body, mut headers) = tokio::task::spawn_blocking(move || {
        let mut db = open(&state.database).map_err(internal)?;
        render(&mut db, &id, &state.host, options.format)
    }).await.map_err(internal)??;
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok((headers, body).into_response())
}

fn render(db: &mut Connection, id: &str, host: &str, format:Format) -> Result<(String, HeaderMap)> {
    let tx = db.transaction().map_err(internal)?;
    let enabled = |key: &str, default| setting(&tx, key).map_err(internal)
        .map(|value| value.map_or(default, |value| matches!(value.as_str(), "true" | "1")));
    if !enabled("subEnable", true)? {
        return Err(StatusCode::NOT_FOUND);
    }
    // Advanced policies and alternate renderers must keep using the legacy service
    // until their Rust equivalents enforce the same limits and output.
    for key in ["subInfoNodeEnable", "subJsonAutoDetect", "subClashAutoDetect",
                "subEnableRouting", "subHappAlwaysHwid", "subHappAutoDetect", "subIncyEnableRouting",
                "subCalendarExpireInclusive"] {
        if enabled(key, false)? {
            return Err(StatusCode::NOT_IMPLEMENTED);
        }
    }
    let extra: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM client_external_links AS l JOIN clients AS c ON c.id=l.client_id WHERE c.sub_id=?1)
",
        [id], |row| row.get(0),
    ).map_err(internal)?;
    if extra {
        return Err(StatusCode::NOT_IMPLEMENTED);
    }
    let remarks = setting(&tx, "remarkTemplate").map_err(internal)?;
    if remarks.as_deref().is_some_and(|value| !matches!(
        value, "{{INBOUND}}-{{EMAIL}}|📊{{TRAFFIC_LEFT}}|⏳{{DAYS_LEFT}}D"
    )) {
        return Err(StatusCode::NOT_IMPLEMENTED);
    }

    let mut output = String::new();
    let mut items=Vec::new();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(internal)?;
    let now = i64::try_from(now.as_millis()).map_err(internal)?;
    let global: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM client_global_traffics AS g JOIN clients AS c ON c.email=g.email
                        WHERE c.sub_id=?1 AND g.updated_at>=?2)",
        (id, now.saturating_sub(24 * 60 * 60 * 1000)), |row| row.get(0),
    ).map_err(internal)?;
    if global {
        return Err(StatusCode::NOT_IMPLEMENTED);
    }
    {
        let mut rows = tx.prepare(
            "SELECT i.protocol, i.port, COALESCE(i.remark,''), COALESCE(i.stream_settings,'{}'),
                    COALESCE(i.settings,'{}'), COALESCE(c.uuid,''), COALESCE(c.password,''),
                    COALESCE(c.limit_hwid,0), COALESCE(i.listen,''), i.node_id,
                    COALESCE(i.share_addr_strategy,''), COALESCE(i.share_addr,''),
                    COALESCE(c.enable,0), COALESCE(c.expiry_time,0), COALESCE(c.total_gb,0),
                    COALESCE(t.enable,1), COALESCE(t.up,0), COALESCE(t.down,0),
                    EXISTS(SELECT 1 FROM hosts AS h WHERE h.inbound_id=i.id),
                    EXISTS(SELECT 1 FROM inbound_fallbacks AS f WHERE f.child_id=i.id),
                    COALESCE(t.total,0), COALESCE(t.expiry_time,0), COALESCE(ci.flow_override,''), COALESCE(i.disable_flow,0), COALESCE(c.security,''), COALESCE(c.auth,'')
             FROM clients AS c
             JOIN client_inbounds AS ci ON ci.client_id=c.id
             JOIN inbounds AS i ON i.id=ci.inbound_id
             LEFT JOIN client_traffics AS t ON t.email=c.email
             WHERE c.sub_id=?1 AND i.enable=1 AND COALESCE(i.exclude_from_sub,0)=0
               AND NOT EXISTS (
                 SELECT 1 FROM delegated_clients d LEFT JOIN delegated_admins a ON a.id=d.admin_id
                 WHERE (d.client_id=c.id OR (d.client_id IS NULL AND d.initial_email=c.email))
                 AND (a.id IS NULL OR COALESCE(a.enabled,0)<>1 OR COALESCE(a.used_bytes,-1)<0
                   OR a.used_bytes>=COALESCE(a.quota_bytes,0)
                   OR NOT EXISTS(SELECT 1 FROM delegated_inbound_grants g
                                 WHERE g.group_id=a.group_id AND g.inbound_id=i.id)))
             ORDER BY i.sub_sort_index, i.id, c.id LIMIT 513",
        ).map_err(internal)?;
        let mut rows = rows.query([id]).map_err(internal)?;
        let mut count = 0;
        while let Some(row) = rows.next().map_err(internal)? {
            count += 1;
            if count > 512 || row.get::<_, i64>(7).map_err(internal)? != 0
                || row.get::<_, Option<i64>>(9).map_err(internal)?.is_some()
                || row.get::<_, bool>(18).map_err(internal)? || row.get::<_, bool>(19).map_err(internal)?
            {
                return Err(StatusCode::NOT_IMPLEMENTED);
            }
            let listen: String = row.get(8).map_err(internal)?;
            let mode: String = row.get(10).map_err(internal)?;
            let advertised: String = row.get(11).map_err(internal)?;
            if !matches!(listen.as_str(), "" | "0.0.0.0" | "::") || !matches!(mode.as_str(), "" | "node" | "custom") {
                return Err(StatusCode::NOT_IMPLEMENTED);
            }
            let expires: i64 = row.get(13).map_err(internal)?;
            let quota: i64 = row.get(14).map_err(internal)?;
            let runtime_quota: i64 = row.get(20).map_err(internal)?;
            let runtime_expiry: i64 = row.get(21).map_err(internal)?;
            let used = row.get::<_, i64>(16).map_err(internal)?.saturating_add(row.get(17).map_err(internal)?);
            if !row.get::<_, bool>(12).map_err(internal)? || !row.get::<_, bool>(15).map_err(internal)?
                || [expires, runtime_expiry].into_iter().any(|expiry| expiry > 0 && expiry <= now)
                || [quota, runtime_quota].into_iter().any(|limit| limit > 0 && used >= limit)
            {
                continue;
            }
            let destination = if mode == "custom" && !advertised.trim().is_empty() {
                url::Host::parse(advertised.trim()).map_err(internal)?.to_string()
            } else {
                host.to_owned()
            };
            let protocol: String = row.get(0).map_err(internal)?;
            let port: u16 = row.get(1).map_err(internal)?;
            let label: String = row.get(2).map_err(internal)?;
            let stream: String = row.get(3).map_err(internal)?;
            let protocol_settings: String = row.get(4).map_err(internal)?;
            let credential: String = row.get(match protocol.as_str() {
                "trojan" | "shadowsocks" => 6,
                "hysteria" => 25,
                _ => 5,
            }).map_err(internal)?;
            let flow: String = row.get(22).map_err(internal)?;
            let disable_flow: bool = row.get(23).map_err(internal)?;
            let stream = serde_json::from_str(&stream).map_err(internal)?;
            let settings = serde_json::from_str(&protocol_settings).map_err(internal)?;
            let link = if protocol == "vmess" {
                let security: String = row.get(24).map_err(internal)?;
                vmess_link(&credential, &destination, port, &label, &stream, &security)?
            } else if protocol == "shadowsocks" || protocol == "hysteria" {
                supported_native_link(&protocol, &credential, &destination, port, &label, &stream, &settings)?
            } else {
                share_link(&protocol, &credential, &destination, port, &label,
                    &stream, &settings, id, if disable_flow { "" } else { &flow })?
            };
            if format!=Format::Raw{
                items.push(structured(format,&link,&format!("{count} - {label}"),&credential,&destination,port)?);
            }
            output.push_str(&link);
            output.push('\n');
        }
    }
    if output.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut headers = metadata(&tx, id, now)?;
    if format!=Format::Raw {
        let data=if format==Format::Clash{serde_json::json!({"proxies":items})}else{Value::Array(items)};
        headers.insert(header::CONTENT_TYPE,HeaderValue::from_static("application/json"));
        return Ok((serde_json::to_string(&data).map_err(internal)?,headers));
    }
    if enabled("subEncrypt", true)? {
        output = BASE64.encode(output.as_bytes());
    }
    Ok((output, headers))
}

fn metadata(db: &Connection, id: &str, now: i64) -> Result<HeaderMap> {
    let mut query = db.prepare(
        "SELECT COALESCE(t.up,0), COALESCE(t.down,0),
                COALESCE(NULLIF(t.total,0), c.total_gb,0),
                COALESCE(NULLIF(t.expiry_time,0),c.expiry_time,0)
         FROM clients c JOIN client_traffics t ON t.email=c.email
         WHERE c.sub_id=?1 AND EXISTS (
             SELECT 1 FROM client_inbounds ci JOIN inbounds i ON i.id=ci.inbound_id
              WHERE ci.client_id=c.id AND i.enable=1 AND i.protocol IN
                ('vless','vmess','trojan','shadowsocks','hysteria','wireguard','amneziawg','mtproto','tuic','masque')
         )",
    ).map_err(internal)?;
    let mut rows = query.query([id]).map_err(internal)?;
    let (mut up, mut down, mut total, mut expires) = (0_i64, 0_i64, 0_i64, 0_i64);
    let mut first = true;
    while let Some(row) = rows.next().map_err(internal)? {
        up = up.saturating_add(row.get(0).map_err(internal)?);
        down = down.saturating_add(row.get(1).map_err(internal)?);
        let quota: i64 = row.get(2).map_err(internal)?;
        let expiry: i64 = row.get(3).map_err(internal)?;
        let expiry = if expiry < 0 { now.saturating_sub(expiry) } else { expiry };
        if first {
            total = quota;
            expires = expiry;
            first = false;
        } else {
            total = if total == 0 || quota == 0 { 0 } else { total.saturating_add(quota) };
            if expires != expiry { expires = 0; }
        }
    }

    let mut headers = HeaderMap::new();
    let userinfo = format!("upload={up}; download={down}; total={total}; expire={}", expires / 1000);
    headers.insert("subscription-userinfo", HeaderValue::from_str(&userinfo).map_err(internal)?);
    let interval = setting(db, "subUpdates").map_err(internal)?.unwrap_or_else(|| "12".into());
    headers.insert("profile-update-interval", HeaderValue::from_str(&interval).map_err(internal)?);
    for (setting_key, header_name) in [("subTitle", "profile-title"), ("subAnnounce", "announce")] {
        if let Some(value) = setting(db, setting_key).map_err(internal)?.filter(|value| !value.is_empty()) {
            let encoded = format!("base64:{}", BASE64.encode(value.as_bytes()));
            headers.insert(header_name, HeaderValue::from_str(&encoded).map_err(internal)?);
        }
    }
    if let Some(value) = setting(db, "subSupportUrl").map_err(internal)?.filter(|value| !value.is_empty()) {
        headers.insert("support-url", HeaderValue::from_str(&value).map_err(internal)?);
    }
    if setting(db, "subProfileMode").map_err(internal)?.as_deref() == Some("custom") {
        if let Some(value) = setting(db, "subProfileUrl").map_err(internal)?.filter(|value| !value.is_empty()) {
            headers.insert("profile-web-page-url", HeaderValue::from_str(&value).map_err(internal)?);
        }
    }
    Ok(headers)
}

fn supported_native_link(
    protocol: &str, credential: &str, host: &str, port: u16, label: &str,
    stream: &Value, settings: &Value,
) -> Result<String> {
    if credential.is_empty() || port == 0
        || stream["externalProxy"].as_array().is_some_and(|entries| !entries.is_empty())
    {
        return Err(StatusCode::NOT_IMPLEMENTED);
    }
    let network = text(stream, "/network");
    let security = text(stream, "/security");
    let mut params: BTreeMap<&str, &str> = BTreeMap::new();
    let scheme;
    let user;
    if protocol == "shadowsocks" {
        if !matches!(network, "" | "tcp") || !matches!(security, "" | "none" | "tls")
            || !matches!(text(stream, "/tcpSettings/header/type"), "" | "none")
            || stream.get("finalmask").is_some_and(|value| !value.is_null())
        {
            return Err(StatusCode::NOT_IMPLEMENTED);
        }
        let method = text(settings, "/method");
        if method.is_empty() || matches!(method, "none" | "plain") {
            return Err(StatusCode::NOT_IMPLEMENTED);
        }
        user = if method.starts_with("2022") {
            let server = text(settings, "/password");
            if server.is_empty() {
                return Err(StatusCode::NOT_IMPLEMENTED);
            }
            format!("{}:{}:{}", encode(method, true), encode(server, true), encode(credential, true))
        } else {
            data_encoding::BASE64URL_NOPAD.encode(format!("{method}:{credential}").as_bytes())
        };
        scheme = "ss";
        params.insert("type", network);
    } else {
        scheme = if settings["version"].as_i64() == Some(1) { "hysteria" } else { "hysteria2" };
        if !matches!(security, "" | "tls") {
            return Err(StatusCode::NOT_IMPLEMENTED);
        }
        user = encode(credential, false);
        if let Some(mask) = stream.get("finalmask").filter(|value| !value.is_null()) {
            let mask = mask.as_object().ok_or(StatusCode::NOT_IMPLEMENTED)?;
            let udp = mask.get("udp").and_then(Value::as_array).ok_or(StatusCode::NOT_IMPLEMENTED)?;
            if mask.keys().any(|key| key != "udp") || udp.len() != 1
                || udp[0]["type"] != "salamander"
            {
                return Err(StatusCode::NOT_IMPLEMENTED);
            }
            let options = udp[0]["settings"].as_object().ok_or(StatusCode::NOT_IMPLEMENTED)?;
            let password = text(&udp[0], "/settings/password");
            if password.is_empty() || options.keys().any(|field| field != "password") {
                return Err(StatusCode::NOT_IMPLEMENTED);
            }
            params.insert("obfs", "salamander");
            params.insert("obfs-password", password);
        }
    }
    let alpn = stream.pointer("/tlsSettings/alpn").and_then(Value::as_array).into_iter()
        .flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(",");
    if protocol == "hysteria" || security == "tls" {
        params.insert("security", "tls");
        let tls = &stream["tlsSettings"];
        if tls["settings"].as_object().is_some_and(|options| options.keys().any(|key| key != "fingerprint")) {
            return Err(StatusCode::NOT_IMPLEMENTED);
        }
        if !alpn.is_empty() { params.insert("alpn", &alpn); }
        if tls.get("serverName").is_some() { params.insert("sni", text(tls, "/serverName")); }
        if tls.pointer("/settings/fingerprint").is_some() { params.insert("fp", text(tls, "/settings/fingerprint")); }
    }
    let query = params.into_iter().map(|(key, value)| format!("{key}={}", encode(value, true)))
        .collect::<Vec<_>>().join("&");
    let mut result = format!("{scheme}://{user}@{host}:{port}?{query}");
    if !label.is_empty() {
        result.push('#');
        result.push_str(&encode(label, false));
    }
    Ok(result)
}

fn vmess_link(
    credential: &str, host: &str, port: u16, label: &str, stream: &Value, cipher: &str,
) -> Result<String> {
    let security = text(stream, "/security");
    if !matches!(security, "" | "none" | "tls") {
        return Err(StatusCode::NOT_IMPLEMENTED);
    }
    // The string-link transports share the same path, host and TLS hints.
    let link = share_link("trojan", credential, host, port, "", stream,
        &Value::Null, "", "")?;
    let query = link.split_once('?').ok_or(StatusCode::INTERNAL_SERVER_ERROR)?.1;
    let params: BTreeMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).collect();
    let value = |key| params.get(key).map(|value| value.as_ref()).unwrap_or_default();
    let transport = value("type");
    let header = match transport {
        "tcp" => text(stream, "/tcpSettings/header/type"),
        "grpc" if value("mode") == "multi" => "multi",
        _ => "none",
    };
    let cipher = if matches!(cipher, "" | "none" | "zero") { "auto" } else { cipher };
    let mut vmess = serde_json::json!({
        "v":"2", "add":host.trim_start_matches('[').trim_end_matches(']'), "port":port, "type":header,
        "net":transport, "tls":security, "id":credential, "scy":cipher, "ps":label
    });
    if transport == "grpc" {
        vmess["path"] = value("serviceName").into();
        vmess["authority"] = value("authority").into();
    } else {
        for key in ["path", "host"] {
            if params.contains_key(key) {
                vmess[key] = value(key).into();
            }
        }
    }
    for key in ["sni", "alpn", "fp", "ech", "vcn", "pcs", "cs"] {
        if params.contains_key(key) {
            vmess[key] = value(key).into();
        }
    }
    let bytes = serde_json::to_vec_pretty(&vmess).map_err(internal)?;
    Ok(format!("vmess://{}", BASE64.encode(&bytes)))
}

fn encode(input: &str, spaces_as_plus: bool) -> String {
    use std::fmt::Write as _;
    let mut output = String::new();
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            output.push(char::from(b));
        } else if b == b' ' && spaces_as_plus {
            output.push('+');
        } else {
            let _ = write!(output, "%{b:02X}");
        }
    }
    output
}

fn text<'a>(value: &'a Value, path: &str) -> &'a str {
    value.pointer(path).and_then(Value::as_str).unwrap_or_default()
}

fn share_host(headers: &Value) -> &str {
    headers.as_object().and_then(|headers| headers.iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("host"))).map(|(_, value)| value)
        .and_then(|value| value.as_str().or_else(|| value.get(0).and_then(Value::as_str)))
        .unwrap_or_default()
}

fn share_link(
    protocol: &str, credential: &str, host: &str, port: u16, label: &str,
    stream: &Value, settings: &Value, sub_id: &str, flow: &str,
) -> Result<String> {
    let transport = text(stream, "/network");
    let security = text(stream, "/security");
    if credential.is_empty() || port == 0 || !matches!(protocol, "vless" | "trojan")
        || !matches!(transport, "tcp" | "ws" | "grpc" | "httpupgrade" | "xhttp")
        || !matches!(security, "" | "none" | "tls" | "reality")
        || stream.get("finalmask").is_some_and(|mask| !mask.is_null())
        || stream["externalProxy"].as_array().is_some_and(|entries| !entries.is_empty())
    {
        return Err(StatusCode::NOT_IMPLEMENTED);
    }
    let mut params = BTreeMap::from([
        ("security", if security.is_empty() { "none" } else { security }),
        ("type", transport),
    ]);
    if protocol == "vless" {
        let encryption = text(settings, "/encryption");
        params.insert("encryption", if encryption.is_empty() { "none" } else { encryption });
    }
    if transport == "tcp" {
        let header = &stream["tcpSettings"]["header"];
        match text(header, "/type") {
            "" | "none" => {}
            "http" => {
                let request = &header["request"];
                if let Some(paths) = request["path"].as_array().filter(|paths| !paths.is_empty()) {
                    params.insert("path", paths[0].as_str().unwrap_or_default());
                }
                let response_host = share_host(&header["response"]["headers"]);
                let host = if response_host.is_empty() { share_host(&request["headers"]) } else { response_host };
                params.insert("host", host);
                params.insert("headerType", "http");
            }
            _ => return Err(StatusCode::NOT_IMPLEMENTED),
        }
    } else if transport == "xhttp" {
        let opts=&stream["xhttpSettings"];
        let mode=text(opts,"/mode");
        if security=="reality" || !matches!(mode,""|"auto"|"packet-up"|"stream-up"|"stream-one")
            || opts.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"path"|"mode"|"host"))){
            return Err(StatusCode::NOT_IMPLEMENTED);
        }
        params.insert("mode",if mode.is_empty(){"auto"}else{mode});
        params.insert("path",opts["path"].as_str().unwrap_or("/"));
        params.insert("host",text(opts,"/host"));
    } else if transport == "grpc" {
        params.insert("serviceName", text(stream, "/grpcSettings/serviceName"));
        params.insert("authority", text(stream, "/grpcSettings/authority"));
        if stream.pointer("/grpcSettings/multiMode").and_then(Value::as_bool) == Some(true) {
            params.insert("mode", "multi");
        }
    } else {
        let transport = &stream[if transport == "ws" { "wsSettings" } else { "httpupgradeSettings" }];
        let direct_host = text(transport, "/host");
        let header_host = share_host(&transport["headers"]);
        params.insert("host", if direct_host.is_empty() { header_host } else { direct_host });
        params.insert("path", text(transport, "/path"));
    }
    let alpn = stream.pointer("/tlsSettings/alpn").and_then(Value::as_array).into_iter()
        .flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(",");
    let pins;
    if security == "tls" {
        let tls = &stream["tlsSettings"];
        let options = &tls["settings"];
        const SUPPORTED: [&str; 5] = [
            "fingerprint", "echConfigList", "verifyPeerCertByName", "pinnedPeerCertSha256", "cipherSuites",
        ];
        if options.as_object().is_some_and(|options| options.keys().any(|key| !SUPPORTED.contains(&key.as_str()))) {
            return Err(StatusCode::NOT_IMPLEMENTED);
        }
        if !alpn.is_empty() { params.insert("alpn", &alpn); }
        if tls.get("serverName").is_some() { params.insert("sni", text(tls, "/serverName")); }
        if options.get("fingerprint").is_some() { params.insert("fp", text(options, "/fingerprint")); }
        for (path, key) in [("/echConfigList", "ech"), ("/cipherSuites", "cs")] {
            let value = text(options, path);
            if !value.is_empty() {
                params.insert(key, value);
            }
        }
        let peer_name = text(options, "/verifyPeerCertByName").trim();
        if !peer_name.is_empty() {
            params.insert("vcn", peer_name);
        }
        pins = options["pinnedPeerCertSha256"].as_array().into_iter().flatten()
            .filter_map(Value::as_str).filter(|pin| !pin.is_empty()).collect::<Vec<_>>().join(",");
        if !pins.is_empty() {
            params.insert("pcs", &pins);
        }
    }
    let spider;
    if security == "reality" {
        let reality = &stream["realitySettings"];
        let public_key = text(reality, "/settings/publicKey");
        if public_key.is_empty() {
            return Err(StatusCode::NOT_IMPLEMENTED);
        }
        params.insert("pbk", public_key);
        for (field, key) in [("serverNames", "sni"), ("shortIds", "sid")] {
            if let Some(choices) = reality[field].as_array().filter(|choices| !choices.is_empty()) {
                let mut entropy = [0; 8];
                getrandom::fill(&mut entropy).map_err(internal)?;
                let idx = (u64::from_ne_bytes(entropy) % choices.len() as u64) as usize;
                params.insert(key, choices[idx].as_str().ok_or(StatusCode::NOT_IMPLEMENTED)?);
            }
        }
        for (path, key) in [("/settings/fingerprint", "fp"), ("/settings/mldsa65Verify", "pqv")] {
            let value = text(reality, path);
            if !value.is_empty() {
                params.insert(key, value);
            }
        }
        let seed = text(reality, "/settings/spiderX");
        let digest = format!("{:x}", Sha256::digest(format!("{seed}|{sub_id}").as_bytes()));
        spider = if let Some((_, query)) = seed.split_once('?').filter(|(_, query)| !query.is_empty()) {
            format!("/{}?{query}", &digest[..15])
        } else {
            format!("/{}", &digest[..15])
        };
        params.insert("spx", &spider);
        if protocol == "vless" {
            params.insert("support-x25519mlkem768", "true");
        }
    }
    let vless_encrypted = ["/encryption", "/decryption"].iter()
        .map(|path| text(settings, path)).any(|value| !matches!(value, "" | "none"));
    if !flow.is_empty() && ((protocol == "vless" && (vless_encrypted ||
        (transport == "tcp" && matches!(security, "tls" | "reality"))))
        || (protocol == "trojan" && transport == "tcp" && security == "reality"))
    {
        params.insert("flow", flow);
    }
    let query = params.into_iter().map(|(key, value)| format!("{key}={}", encode(value, true)))
        .collect::<Vec<_>>().join("&");
    let mut result = format!("{protocol}://{}@{host}:{port}?{query}", encode(credential, false));
    if !label.is_empty() {
        result.push('#');
        result.push_str(&encode(label, false));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tower::ServiceExt;

    #[tokio::test]
    async fn stored_subscription_path_serves_existing_id_and_rejects_hwid_clients() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("panel.db");
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(r#"
             CREATE TABLE settings (id INTEGER, key TEXT, value TEXT);
             CREATE TABLE clients (id INTEGER, email TEXT, sub_id TEXT, uuid TEXT, password TEXT,
                 limit_hwid INTEGER, enable INTEGER, expiry_time INTEGER, total_gb INTEGER, security TEXT, auth TEXT);
             CREATE TABLE client_inbounds (client_id INTEGER, inbound_id INTEGER, flow_override TEXT);
             CREATE TABLE inbounds (id INTEGER, protocol TEXT, port INTEGER, remark TEXT, stream_settings TEXT,
                 settings TEXT, listen TEXT, node_id INTEGER, share_addr_strategy TEXT, share_addr TEXT,
                 enable INTEGER, exclude_from_sub INTEGER, sub_sort_index INTEGER, disable_flow INTEGER);
             CREATE TABLE client_traffics (email TEXT, enable INTEGER, up INTEGER, down INTEGER,
                 total INTEGER, expiry_time INTEGER);
             CREATE TABLE client_global_traffics (email TEXT, updated_at INTEGER);
             CREATE TABLE hosts (inbound_id INTEGER);
             CREATE TABLE inbound_fallbacks (child_id INTEGER);
             CREATE TABLE client_external_links (client_id INTEGER);
             CREATE TABLE delegated_clients (client_id INTEGER, initial_email TEXT, admin_id INTEGER);
             CREATE TABLE delegated_admins (id INTEGER, enabled INTEGER, used_bytes INTEGER, quota_bytes INTEGER, group_id INTEGER);
             CREATE TABLE delegated_inbound_grants (group_id INTEGER, inbound_id INTEGER);
             INSERT INTO settings VALUES (1,'subPath','/legacy/sub/'),(2,'subEncrypt','true'),
                 (3,'subTitle','Existing profile'),(4,'subUpdates','5');
             INSERT INTO clients VALUES (4,'test','old-id','existing-uuid','',0,1,0,0,'','');
             INSERT INTO client_inbounds VALUES (4,7,'');
             INSERT INTO client_traffics VALUES ('test',1,5,8,150,0);
             INSERT INTO inbounds VALUES (7,'vless',2083,'Office','{"network":"ws","security":"tls","wsSettings":{"path":"/fixed"}}',
                 '{}','',NULL,'custom','cdn.example.test',1,0,1,0);
        "#).unwrap();
        let app = preview(&db_path, "example.test").unwrap();
        let request = |path:&str| axum::http::Request::builder().uri(path)
            .body(axum::body::Body::empty()).unwrap();
        let response = app.clone().oneshot(request("/legacy/sub/old-id")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["subscription-userinfo"], "upload=5; download=8; total=150; expire=0");
        assert_eq!(response.headers()["profile-update-interval"], "5");
        assert_eq!(response.headers()["profile-title"], "base64:RXhpc3RpbmcgcHJvZmlsZQ==");
        let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        let decoded = String::from_utf8(BASE64.decode(&body).unwrap()).unwrap();
        assert_eq!(decoded, "vless://existing-uuid@cdn.example.test:2083?encryption=none&host=&path=%2Ffixed&security=tls&type=ws#Office\n");
        for format in ["json","clash"] {
            let uri=format!("/legacy/sub/old-id?format={format}");
            let response=app.clone().oneshot(request(uri.as_str())).await.unwrap();
            assert_eq!(response.status(),StatusCode::OK);
            let payload:Value=serde_json::from_slice(&axum::body::to_bytes(response.into_body(),65536).await.unwrap()).unwrap();
            if format=="json"{
                assert_eq!(payload[0]["outbounds"][0]["settings"]["vnext"][0]["users"][0]["id"],"existing-uuid");
                assert_eq!(payload[0]["outbounds"][0]["streamSettings"]["wsSettings"]["path"],"/fixed");
            }else{
                assert_eq!(payload["proxies"][0]["uuid"],"existing-uuid");
                assert_eq!(payload["proxies"][0]["ws-opts"]["path"],"/fixed");
            }
        }
        assert_eq!(app.clone().oneshot(request("/legacy/sub/absent")).await.unwrap().status(), StatusCode::NOT_FOUND);
        db.execute("UPDATE clients SET limit_hwid=1 WHERE id=4", []).unwrap();
        assert_eq!(app.oneshot(request("/legacy/sub/old-id")).await.unwrap().status(), StatusCode::NOT_IMPLEMENTED);
    }

    #[test]
    fn vmess_tcp_http_and_tls_forward_existing_client_parameters() {
        let stream = json!({
            "network": "tcp", "security": "tls",
            "tcpSettings": { "header": {
                "type": "http",
                "request": {"path": ["/legacy"], "headers": {"Host": ["request.example.test"]}},
                "response": {"headers": {"HOST": "response.example.test"}}
            }},
            "tlsSettings": { "settings": {
                "echConfigList": "legacy-ech",
                "verifyPeerCertByName": "  verify.example.test ",
                "pinnedPeerCertSha256": ["existing-base64-pin", ""],
                "cipherSuites": "TLS_AES_256_GCM_SHA384"
            }}
        });
        let link = vmess_link("existing-uuid", "cdn.example.test", 443, "office", &stream, "auto").unwrap();
        let data = BASE64.decode(link.strip_prefix("vmess://").unwrap().as_bytes()).unwrap();
        let config: Value = serde_json::from_slice(&data).unwrap();
        for (key, value) in [
            ("type", "http"), ("path", "/legacy"), ("host", "response.example.test"),
            ("ech", "legacy-ech"), ("vcn", "verify.example.test"), ("pcs", "existing-base64-pin"),
            ("cs", "TLS_AES_256_GCM_SHA384"),
        ] {
            assert_eq!(config[key], value, "{key}");
        }
    }

    #[test]
    fn native_shadowsocks_and_hysteria_links_preserve_credentials() {
        let ss = supported_native_link("shadowsocks", "client/==", "example.test", 443, "office",
            &json!({"network":"tcp"}), &json!({"method":"2022-blake3-aes-128-gcm","password":"server/=="}),
        ).unwrap();
        assert_eq!(ss, "ss://2022-blake3-aes-128-gcm:server%2F%3D%3D:client%2F%3D%3D@example.test:443?type=tcp#office");
        let hy2 = supported_native_link("hysteria", "existing/auth", "example.test", 443, "office",
            &json!({"security":"tls","tlsSettings":{"alpn":["h3"],"serverName":"sni.example.test"},
                "finalmask":{"udp":[{"type":"salamander","settings":{"password":"used password"}}]}}),
            &json!({"version":2}),
        ).unwrap();
        assert_eq!(hy2,"hysteria2://existing%2Fauth@example.test:443?alpn=h3&obfs=salamander&obfs-password=used+password&security=tls&sni=sni.example.test#office");
    }

    #[test]
    fn vless_ws_tls_and_trojan_grpc_keep_existing_credentials() {
        let vless = share_link("vless", "existing-uuid", "example.test", 2083, "Office WS",
            &json!({"network":"ws","security":"tls","wsSettings":{"path":"/custom path","headers":{"Host":"ws.example.test"}},
                "tlsSettings":{"alpn":["http/1.1"],"serverName":"example.test","settings":{"fingerprint":"chrome"}}}),
            &json!({}), "sub-id", "",
        ).unwrap();
        assert_eq!(vless, "vless://existing-uuid@example.test:2083?alpn=http%2F1.1&encryption=none&fp=chrome&host=ws.example.test&path=%2Fcustom+path&security=tls&sni=example.test&type=ws#Office%20WS");
        let trojan = share_link("trojan", "auth/==", "[2001:db8::1]", 443, "grpc",
            &json!({"network":"grpc","security":"tls","grpcSettings":{"serviceName":"office","multiMode":true}}), &json!({}), "sub-id", "",
        ).unwrap();
        assert!(trojan.starts_with("trojan://auth%2F%3D%3D@[2001:db8::1]:443?"));
        assert!(trojan.contains("mode=multi"));
        let vmess = vmess_link("existing-vmess", "example.test", 2083, "Office",
            &json!({"network":"ws","security":"tls","wsSettings":{"path":"/old"}}), "zero",
        ).unwrap();
        let data = BASE64.decode(vmess.strip_prefix("vmess://").unwrap().as_bytes()).unwrap();
        let data: Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(data["id"], "existing-vmess");
        assert_eq!(data["path"], "/old");
        assert_eq!(data["scy"], "auto");
        let reality = share_link("vless", "existing-uuid", "example.test", 443, "Reality",
            &json!({"network":"tcp","security":"reality","realitySettings":{
                "privateKey":"never-link", "serverNames":["sni.example.test"], "shortIds":["abcd"],
                "settings":{"publicKey":"persisted-key","spiderX":"/seed?q=1","fingerprint":"chrome"}
            }}), &json!({}), "sub-id", "xtls-rprx-vision",
        ).unwrap();
        assert!(reality.contains("pbk=persisted-key"));
        assert!(reality.contains("sni=sni.example.test&spx=%2F"));
        assert!(reality.contains("flow=xtls-rprx-vision"));
        assert!(reality.contains("%3Fq%3D1"));
        assert!(!reality.contains("never-link"));
        assert_eq!(share_link("vless", "id", "example.test", 443, "", &json!({"network":"ws","security":"reality"}), &json!({}), "sub-id", ""), Err(StatusCode::NOT_IMPLEMENTED));
    }
}

#[test]
fn reality_profiles_keep_public_material_and_flow(){
    let link="vless://id@server.test:443?security=reality&type=tcp&flow=xtls-rprx-vision&pbk=abc&sid=12&sni=endpoint.test&fp=chrome&spx=%2F";
    let profile=structured(Format::Json,link,"profile","id","server.test",443).unwrap();
    let out=&profile["outbounds"][0];
    assert_eq!(out["streamSettings"]["realitySettings"]["publicKey"],"abc");
    assert_eq!(out["settings"]["vnext"][0]["users"][0]["flow"],"xtls-rprx-vision");
    let proxy=structured(Format::Clash,link,"profile","id","server.test",443).unwrap();
    assert_eq!(proxy["reality-opts"]["short-id"],"12");
    assert_eq!(proxy["flow"],"xtls-rprx-vision");
}

#[test]
fn xhttp_subscription_round_trip(){
    let stream=serde_json::json!({"network":"xhttp","security":"tls","tlsSettings":{"alpn":["h3","h2"]},
        "xhttpSettings":{"mode":"packet-up","path":"/data","host":"cdn.example.org"}});
    let link=share_link("vless","id","example.org",443,"test",&stream,&serde_json::json!({}),"sub","").unwrap();
    let cfg=structured(Format::Json,&link,"test","id","example.org",443).unwrap();
    let out=&cfg["outbounds"][0]["streamSettings"];
    assert_eq!(out["xhttpSettings"],stream["xhttpSettings"]);
    assert_eq!(out["tlsSettings"]["alpn"],stream["tlsSettings"]["alpn"]);
    assert!(structured(Format::Clash,&link,"test","id","example.org",443).is_err());
}
