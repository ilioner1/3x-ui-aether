use std::{collections::BTreeSet, path::Path};

use axum::http::StatusCode;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};

type Result<T> = std::result::Result<T, StatusCode>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CreateClient {
    client: NewClient,
    inbound_ids: Vec<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewClient {
    email: String,
    #[serde(default)] sub_id: String,
    #[serde(default)] id: String,
    #[serde(default)] uuid: String,
    #[serde(default)] password: String,
    #[serde(default)] auth: String,
    #[serde(default)] comment: String,
    #[serde(default = "enabled")] enable: bool,
    #[serde(default, rename = "totalGB", alias = "totalGb")] total_gb: i64,
    #[serde(default)] expiry_time: i64,
    #[serde(default)] tg_id: i64,
    #[serde(flatten)] additional: serde_json::Map<String, Value>,
}

fn enabled() -> bool { true }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EditClient {
    email: Option<String>,
    comment: Option<String>,
    tg_id: Option<i64>,
    enable: Option<bool>,
    #[serde(rename = "totalGB", alias = "totalGb")] total_gb: Option<i64>,
    expiry_time: Option<i64>,
    #[serde(flatten)] additional: serde_json::Map<String, Value>,
}

fn invalid<T>(_: T) -> StatusCode { StatusCode::UNPROCESSABLE_ENTITY }
fn internal<T>(_: T) -> StatusCode { StatusCode::INTERNAL_SERVER_ERROR }

pub(crate) fn check_config(db: &Connection, binary: &Path) -> Result<()> {
    let candidate = crate::runtime_config::render_now(db).map_err(invalid)?;
    let dir = tempfile::tempdir().map_err(internal)?;
    crate::xray::check(binary, dir.path(), "live", candidate).map_err(invalid)
}

fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 256 && !matches!(key, "." | "..")
        && !key.chars().any(|c| c == '/' || c == '\\' || c.is_whitespace() || c.is_control())
}

fn uuid() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(internal)?;
    bytes[6] = (bytes[6] & 15) | 64;
    bytes[8] = (bytes[8] & 63) | 128;
    let hex = data_encoding::HEXLOWER.encode(&bytes);
    Ok(format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]))
}

fn existing_id(db: &Connection, email: &str) -> Result<Option<i64>> {
    db.query_row("SELECT id FROM clients WHERE email=?1 ORDER BY id LIMIT 1", [email],
        |row| row.get(0)).optional().map_err(internal)
}

pub(crate) fn create(db: &mut Connection, binary: &Path, input: CreateClient, now_ms: i64) -> Result<()> {
    let mut client = input.client;
    if client.id.is_empty() {
        client.id = std::mem::take(&mut client.uuid);
    }
    let flow=match client.additional.remove("flow"){
        None|Some(Value::Null)=>String::new(),
        Some(Value::String(v)) if v.is_empty()||v=="xtls-rprx-vision"=>v,
        _=>return Err(StatusCode::UNPROCESSABLE_ENTITY),
    };
    let valid_defaults = client.additional.iter().all(|(key, value)| is_ui_default(key, value));
    if !valid_defaults || (!client.uuid.is_empty() && client.uuid != client.id) || client.tg_id < 0 {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    if !valid_key(&client.email) || (!client.sub_id.is_empty() && !valid_key(&client.sub_id))
        || client.total_gb < 0 || client.comment.len() > 4096
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let inbounds: BTreeSet<_> = input.inbound_ids.into_iter().collect();
    let first = *inbounds.first().filter(|_| inbounds.len() <= 500).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(internal)?;
    if client.sub_id.is_empty() { client.sub_id = uuid()?; }
    let used: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM clients WHERE lower(email)=lower(?1) OR sub_id=?2)
             OR EXISTS(SELECT 1 FROM client_traffics WHERE lower(email)=lower(?1))",
        (&client.email, &client.sub_id), |row| row.get(0),
    ).map_err(internal)?;
    if used { return Err(StatusCode::CONFLICT); }

    let mut changes = Vec::new();
    for inbound in &inbounds {
        let row: Option<(String, String)> = tx.query_row(
            "SELECT protocol, COALESCE(settings, '') FROM inbounds
             WHERE id=?1 AND node_id IS NULL AND enable=1",
            [inbound], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(internal)?;
        let Some((protocol, settings)) = row else { return Err(StatusCode::UNPROCESSABLE_ENTITY); };
        let mut settings: Value = if settings.is_empty() { json!({}) } else {
            serde_json::from_str(&settings).map_err(invalid)?
        };
        let object = settings.as_object_mut().ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        let peers = object.entry("clients").or_insert_with(|| json!([]));
        let peers = peers.as_array_mut().ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        if peers.iter().any(|peer| peer["email"].as_str().is_some_and(|email| email.eq_ignore_ascii_case(&client.email))) {
            return Err(StatusCode::CONFLICT);
        }
        let mut entry = json!({
            "email": client.email, "subId": client.sub_id, "totalGB": client.total_gb,
            "expiryTime": client.expiry_time, "enable": client.enable, "comment": client.comment,
            "created_at":now_ms, "updated_at":now_ms, "tgId":client.tg_id,
        });
        if !flow.is_empty(){
            let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM inbounds WHERE id=?1 AND protocol='vless'
                AND COALESCE(disable_flow,0)=0 AND json_extract(stream_settings,'$.network')='tcp'
                AND json_extract(stream_settings,'$.security') IN ('tls','reality'))",[inbound],|r|r.get(0)).map_err(invalid)?;
            if !valid{return Err(StatusCode::UNPROCESSABLE_ENTITY);}
            entry["flow"]=json!(flow);
        }
        let (key, secret) = match protocol.as_str() {
            "vless" | "vmess" => {
                if client.id.is_empty() { client.id = uuid()?; }
                ("id", &client.id)
            }
            "trojan" | "masque" | "shadowsocks" => {
                if client.password.is_empty() { client.password = uuid()?.replace('-', ""); }
                ("password", &client.password)
            }
            "hysteria" => {
                if client.auth.is_empty() { client.auth = uuid()?.replace('-', ""); }
                ("auth", &client.auth)
            }
            _ => return Err(StatusCode::UNPROCESSABLE_ENTITY),
        };
        if peers.iter().any(|peer| peer[key].as_str() == Some(secret.as_str())) {
            return Err(StatusCode::CONFLICT);
        }
        entry[key] = secret.clone().into();
        peers.push(entry);
        changes.push((*inbound, settings.to_string()));
    }
    tx.execute(
        "INSERT INTO clients (email,sub_id,uuid,password,auth,comment,enable,total_gb,expiry_time,created_at,updated_at,tg_id)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10,?11)",
        params![client.email,client.sub_id,client.id,client.password,client.auth,client.comment,
            client.enable,client.total_gb,client.expiry_time,now_ms,client.tg_id],
    ).map_err(internal)?;
    let id = tx.last_insert_rowid();
    for (inbound, settings) in changes {
        tx.execute("INSERT INTO client_inbounds (client_id,inbound_id,flow_override,created_at)
                    VALUES (?1,?2,?4,?3)", params![id,inbound,now_ms,flow]).map_err(internal)?;
        tx.execute("UPDATE inbounds SET settings=?2 WHERE id=?1", (inbound, settings)).map_err(internal)?;
    }
    tx.execute(
        "INSERT INTO client_traffics (inbound_id,email,enable,up,down,expiry_time,total)
         VALUES (?1,?2,?3,0,0,?4,?5)",
        params![first,client.email,client.enable,client.expiry_time,client.total_gb],
    ).map_err(internal)?;
    check_config(&tx, binary)?;
    tx.commit().map_err(internal)
}

fn is_ui_default(key: &str, value: &Value) -> bool {
    match key {
        "flow" | "group" => value.is_null() || value.as_str() == Some(""),
        "clientHostRuleIds" => value.is_null() || value.as_array().is_some_and(Vec::is_empty),
        "reverse" => value.is_null(),
        "security" => matches!(value.as_str(), Some("" | "auto")),
        "trafficReset" => matches!(value.as_str(), Some("" | "never")),
        "trafficResetDay" => matches!(value.as_i64(), Some(0 | 1)),
        "limitIp" | "limitHwid" | "reset" | "resetDay" | "resetWeekday" | "resetMax" => value.as_i64() == Some(0),
        _ => false,
    }
}


pub(crate) fn edit(db: &mut Connection, binary: &Path, email: &str, input: EditClient, now_ms: i64) -> Result<()> {
    if input.email.as_deref().is_some_and(|new| new != email)
        || input.comment.as_deref().is_some_and(|comment| comment.len() > 4096)
        || input.tg_id.is_some_and(|id| id < 0)
        || input.total_gb.is_some_and(|quota| quota < 0)
        || (input.comment.is_none() && input.tg_id.is_none() && input.enable.is_none()
            && input.total_gb.is_none() && input.expiry_time.is_none())
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(internal)?;
    let id = existing_id(&tx, email)?.ok_or(StatusCode::NOT_FOUND)?;
    let stored: (String, String, String, String) = tx.query_row(
        "SELECT COALESCE(sub_id,''), COALESCE(uuid,''), COALESCE(password,''), COALESCE(auth,'')
         FROM clients WHERE id=?1", [id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
    ).map_err(internal)?;
    if input.additional.iter().any(|(key, value)| {
        let old = match key.as_str() {
            "subId" => &stored.0, "id" | "uuid" => &stored.1,
            "password" => &stored.2, "auth" => &stored.3,
            _ => return !is_ui_default(key, value),
        };
        value.as_str() != Some(old.as_str())
    }) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let changes = {
        let mut query = tx.prepare(
            "SELECT i.id, COALESCE(i.settings,'') FROM client_inbounds AS ci
             JOIN inbounds AS i ON i.id=ci.inbound_id WHERE ci.client_id=?1",
        ).map_err(internal)?;
        let rows = query.query_map([id], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
            .map_err(internal)?;
        let mut writes = Vec::new();
        for row in rows {
            let (id, raw) = row.map_err(internal)?;
            if raw.is_empty() { continue; }
            let mut value: Value = serde_json::from_str(&raw).map_err(invalid)?;
            let Some(clients) = value.get_mut("clients").and_then(Value::as_array_mut) else { continue; };
            let mut changed = false;
            for peer in clients {
                if peer["email"].as_str() == Some(email) {
                    if let Some(comment) = &input.comment { peer["comment"] = comment.clone().into(); }
                    if let Some(tg_id) = input.tg_id { peer["tgId"] = tg_id.into(); }
                    if let Some(enable) = input.enable { peer["enable"] = enable.into(); }
                    if let Some(quota) = input.total_gb { peer["totalGB"] = quota.into(); }
                    if let Some(expiry) = input.expiry_time { peer["expiryTime"] = expiry.into(); }
                    peer["updated_at"] = now_ms.into();
                    changed = true;
                }
            }
            if changed { writes.push((id, value.to_string())); }
        }
        writes
    };
    tx.execute("UPDATE clients SET comment=COALESCE(?2,comment), tg_id=COALESCE(?3,tg_id),
                enable=COALESCE(?4,enable), total_gb=COALESCE(?5,total_gb),
                expiry_time=COALESCE(?6,expiry_time), updated_at=?7 WHERE id=?1",
        params![id,input.comment,input.tg_id,input.enable,input.total_gb,input.expiry_time,now_ms]).map_err(internal)?;
    if input.enable.is_some() || input.total_gb.is_some() || input.expiry_time.is_some() {
        tx.execute(
            "UPDATE client_traffics SET enable=COALESCE(?2,enable), total=COALESCE(?3,total),
                 expiry_time=COALESCE(?4,expiry_time) WHERE email=?1",
            (email,input.enable,input.total_gb,input.expiry_time),
        ).map_err(internal)?;
    }
    for change in changes {
        tx.execute("UPDATE inbounds SET settings=?2 WHERE id=?1", change).map_err(internal)?;
    }
    check_config(&tx, binary)?;
    tx.commit().map_err(internal)
}

pub(crate) fn delete(db: &mut Connection, binary: &Path, email: &str, keep_traffic: bool) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(internal)?;
    let id = existing_id(&tx, email)?.ok_or(StatusCode::NOT_FOUND)?;
    let guarded: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM clients WHERE id=?1 AND COALESCE(group_name,'')<>'')
             OR EXISTS(SELECT 1 FROM delegated_clients WHERE client_id=?1)
             OR EXISTS(SELECT 1 FROM client_inbounds ci JOIN inbounds i ON i.id=ci.inbound_id
                 WHERE ci.client_id=?1 AND
                   (i.node_id IS NOT NULL OR i.protocol NOT IN ('vless','vmess','trojan','masque','hysteria','shadowsocks')))",
        [id], |row| row.get(0),
    ).map_err(internal)?;
    if guarded {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let changes = {
        let mut query = tx.prepare(
            "SELECT i.id, COALESCE(i.settings,'') FROM client_inbounds AS ci
             JOIN inbounds AS i ON i.id=ci.inbound_id WHERE ci.client_id=?1",
        ).map_err(internal)?;
        let rows = query.query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .map_err(internal)?;
        let mut changes = Vec::new();
        for row in rows {
            let (inbound, raw) = row.map_err(internal)?;
            if raw.is_empty() { continue; }
            let mut value: Value = serde_json::from_str(&raw).map_err(invalid)?;
            if let Some(peers) = value.get_mut("clients").and_then(Value::as_array_mut) {
                let previous = peers.len();
                peers.retain(|peer| peer["email"].as_str() != Some(email));
                if peers.len() != previous {
                    changes.push((inbound, value.to_string()));
                }
            }
        }
        changes
    };
    for change in changes {
        tx.execute("UPDATE inbounds SET settings=?2 WHERE id=?1", change).map_err(internal)?;
    }
    tx.execute(
        "DELETE FROM client_hwids WHERE sub_id IN (SELECT sub_id FROM clients WHERE id=?1 AND COALESCE(sub_id,'')<>'')
           AND NOT EXISTS (SELECT 1 FROM clients other JOIN clients target ON target.sub_id=other.sub_id
                           WHERE target.id=?1 AND other.id<>?1)",
        [id],
    ).map_err(internal)?;
    tx.execute("DELETE FROM client_external_links WHERE client_id=?1", [id]).map_err(internal)?;
    tx.execute("DELETE FROM client_inbounds WHERE client_id=?1", [id]).map_err(internal)?;
    if !keep_traffic {
        for sql in [
            "DELETE FROM client_traffics WHERE email=?1",
            "DELETE FROM client_global_traffics WHERE email=?1",
            "DELETE FROM inbound_client_ips WHERE client_email=?1",
            "DELETE FROM node_client_traffics WHERE email=?1",
        ] {
            tx.execute(sql, [email]).map_err(internal)?;
        }
    }
    tx.execute("DELETE FROM clients WHERE id=?1", [id]).map_err(internal)?;
    check_config(&tx, binary)?;
    tx.commit().map_err(internal)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InboundSelection {
    inbound_ids: Vec<i64>,
}

pub(crate) fn set_inbounds(
    db: &mut Connection, binary: &Path, email: &str, selection: InboundSelection,
    attach: bool, now_ms: i64,
) -> Result<()> {
    let ids: BTreeSet<_> = selection.inbound_ids.into_iter().collect();
    if ids.len() > 500 || ids.iter().any(|id| *id <= 0) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(internal)?;
    let id = existing_id(&tx, email)?.ok_or(StatusCode::NOT_FOUND)?;
    let data: String = tx.query_row(
        "SELECT json_object('email', email, 'subId', COALESCE(sub_id,''),
            'id', COALESCE(uuid,''), 'password', COALESCE(password,''), 'auth', COALESCE(auth,''),
            'enable', CASE WHEN enable=1 THEN json('true') ELSE json('false') END,
            'totalGB', COALESCE(total_gb,0), 'expiryTime', COALESCE(expiry_time,0),
            'tgId', COALESCE(tg_id,0), 'comment', COALESCE(comment,''),
            'created_at', COALESCE(created_at,0), 'updated_at', COALESCE(updated_at,0))
         FROM clients WHERE id=?1", [id], |r| r.get(0),
    ).map_err(internal)?;
    let data: Value = serde_json::from_str(&data).map_err(internal)?;
    let mut changed = false;
    for inbound in ids {
        let linked: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM client_inbounds WHERE client_id=?1 AND inbound_id=?2)",
            (id, inbound), |r| r.get(0),
        ).map_err(internal)?;
        if linked == attach {
            continue;
        }
        let row: Option<(String, String)> = tx.query_row(
            "SELECT protocol, COALESCE(settings,'') FROM inbounds
             WHERE id=?1 AND node_id IS NULL",
            [inbound], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional().map_err(internal)?;
        let Some((protocol, raw)) = row else { return Err(StatusCode::UNPROCESSABLE_ENTITY); };
        let key = match protocol.as_str() {
            "vless" | "vmess" => "id",
            "trojan" | "masque" | "shadowsocks" => "password",
            "hysteria" => "auth",
            _ => return Err(StatusCode::UNPROCESSABLE_ENTITY),
        };
        let mut settings: Value = if raw.is_empty() { json!({}) } else {
            serde_json::from_str(&raw).map_err(invalid)?
        };
        let peers = settings.as_object_mut().ok_or(StatusCode::UNPROCESSABLE_ENTITY)?
            .entry("clients").or_insert_with(|| json!([]))
            .as_array_mut().ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;

        if attach {
            let credential = data[key].as_str().filter(|value| !value.is_empty())
                .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
            if peers.iter().any(|peer| {
                peer[key].as_str() == Some(credential) ||
                    peer["email"].as_str().is_some_and(|saved| saved.eq_ignore_ascii_case(email))
            }) {
                return Err(StatusCode::CONFLICT);
            }
            let mut peer = data.clone();
            for unused in ["id", "password", "auth"].into_iter().filter(|field| *field != key) {
                peer.as_object_mut().ok_or(StatusCode::INTERNAL_SERVER_ERROR)?.remove(unused);
            }
            peers.push(peer);
            tx.execute(
                "INSERT INTO client_inbounds (client_id,inbound_id,flow_override,created_at)
                 VALUES (?1,?2,'',?3)", (id, inbound, now_ms),
            ).map_err(internal)?;
        } else {
            peers.retain(|peer| peer["email"].as_str() != Some(email));
            tx.execute("DELETE FROM client_inbounds WHERE client_id=?1 AND inbound_id=?2",
                (id, inbound)).map_err(internal)?;
        }
        tx.execute("UPDATE inbounds SET settings=?2 WHERE id=?1", (inbound, settings.to_string()))
            .map_err(internal)?;
        changed = true;
    }
    if changed {
        tx.execute(
            "UPDATE client_traffics SET inbound_id=COALESCE(
                (SELECT MIN(inbound_id) FROM client_inbounds WHERE client_id=?1), inbound_id)
             WHERE email=?2 AND NOT EXISTS (
                 SELECT 1 FROM client_inbounds WHERE client_id=?1 AND inbound_id=client_traffics.inbound_id
             )", (id, email),
        ).map_err(internal)?;
        check_config(&tx, binary)?;
    }
    tx.commit().map_err(internal)
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

    #[test]
    fn creates_and_edits_multi_inbound_client_and_rolls_back_rejected_config() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("xray");
        fs::write(&binary, r#"#!/bin/sh
test "$1" = run && test "$2" = -test && test "$3" = -c || exit 1
if grep -q rejected "$4"; then exit 13; fi
"#).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE settings (id INTEGER PRIMARY KEY, key TEXT, value TEXT);
             INSERT INTO settings VALUES (1,'xrayTemplateConfig','{}');
             CREATE TABLE inbounds (id INTEGER, listen TEXT, port INTEGER, protocol TEXT, tag TEXT,
                 settings TEXT, stream_settings TEXT, sniffing TEXT, disable_flow INTEGER,
                 enable INTEGER, node_id INTEGER);
             INSERT INTO inbounds (id,port,protocol,tag,settings,enable) VALUES
                 (1,10443,'vless','one','{}',1),(2,10444,'vless','two','{}',1);
             CREATE TABLE clients (id INTEGER PRIMARY KEY, email TEXT, sub_id TEXT,
                 uuid TEXT, password TEXT, auth TEXT, reverse TEXT, comment TEXT,
                 enable INTEGER, total_gb INTEGER, expiry_time INTEGER, created_at INTEGER,
                 updated_at INTEGER, tg_id INTEGER, group_name TEXT);
             CREATE TABLE client_inbounds (client_id INTEGER,inbound_id INTEGER,flow_override TEXT,created_at INTEGER);
             CREATE TABLE client_traffics (inbound_id INTEGER,email TEXT,enable INTEGER,up INTEGER,down INTEGER,
                 expiry_time INTEGER,total INTEGER);
             CREATE TABLE client_global_traffics (email TEXT,updated_at INTEGER,up INTEGER,down INTEGER);
             CREATE TABLE outbound_subscriptions (enabled INTEGER);
             CREATE TABLE delegated_clients (client_id INTEGER);
             CREATE TABLE inbound_fallbacks (id INTEGER);
             CREATE TABLE nodes (id INTEGER);
             CREATE TABLE client_hwids (sub_id TEXT);
             CREATE TABLE client_external_links (client_id INTEGER);
             CREATE TABLE inbound_client_ips (client_email TEXT);
             CREATE TABLE node_client_traffics (email TEXT);"
        ).unwrap();
        let selection = |ids: &[i64]| InboundSelection { inbound_ids: ids.to_vec() };
        let request = |email| serde_json::from_value(json!({
            "client":{"email":email,"totalGB":4294967296_i64,"reverse":null,
                "trafficReset":"never","trafficResetDay":1,"security":"auto","limitIp":0,"limitHwid":0,
                "clientHostRuleIds":[],"tgId":18},"inboundIds":[1,2,2]
        })).unwrap();
        assert_eq!(create(&mut db, &binary, request("rejected"), 1000), Err(StatusCode::UNPROCESSABLE_ENTITY));
        for table in ["clients", "client_inbounds", "client_traffics"] {
            let count: i64 = db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0)).unwrap();
            assert_eq!(count, 0);
        }
        let stored: String = db.query_row("SELECT settings FROM inbounds WHERE id=1", [], |row| row.get(0)).unwrap();
        assert_eq!(stored, "{}");
        create(&mut db, &binary, request("existing"), 1000).unwrap();
        let identity = |db: &Connection| db.query_row("SELECT uuid,sub_id FROM clients",
            [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap();
        let original = identity(&db);
        assert_ne!(original.0, original.1);
        let config = crate::runtime_config::render_now(&db).unwrap();
        assert_eq!(config["inbounds"][0]["settings"]["clients"][0]["id"], original.0);
        assert_eq!(config["inbounds"][1]["settings"]["clients"][0]["id"], original.0);
        db.execute("UPDATE client_traffics SET up=7 WHERE email='existing'", []).unwrap();
        set_inbounds(&mut db, &binary, "existing", selection(&[1, 1]), false, 1100).unwrap();
        set_inbounds(&mut db, &binary, "existing", selection(&[1]), false, 1200).unwrap();
        assert_eq!(identity(&db), original);
        let counters = db.query_row("SELECT inbound_id,up FROM client_traffics WHERE email='existing'",
            [], |r| Ok((r.get::<_, i64>(0)?,r.get::<_, i64>(1)?))).unwrap();
        assert_eq!(counters, (2,7));
        assert_eq!(set_inbounds(&mut db, &binary, "existing", selection(&[1,99]), true, 1300),
            Err(StatusCode::UNPROCESSABLE_ENTITY));
        let links: i64 = db.query_row("SELECT count(*) FROM client_inbounds", [], |r| r.get(0)).unwrap();
        assert_eq!(links, 1);
        set_inbounds(&mut db, &binary, "existing", selection(&[1,1]), true, 1400).unwrap();
        let config = crate::runtime_config::render_now(&db).unwrap();
        assert_eq!(config["inbounds"][0]["settings"]["clients"][0]["id"], original.0);
        let patch = serde_json::from_value(json!({
            "comment":"staff","tgId":25,"enable":false,"totalGB":1600,"expiryTime":1234567890000_i64,
            "id":original.0,"uuid":original.0,"subId":original.1,"trafficReset":"never"
        })).unwrap();
        edit(&mut db, &binary, "existing", patch, 2000).unwrap();
        assert_eq!(identity(&db), original);
        let limits = db.query_row("SELECT total,expiry_time FROM client_traffics WHERE email='existing'",
            [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))).unwrap();
        assert_eq!(limits, (1600, 1234567890000));
        let config = crate::runtime_config::render_now(&db).unwrap();
        assert_eq!(config["inbounds"][0]["settings"]["clients"], json!([]));
        assert_eq!(config["inbounds"][1]["settings"]["clients"], json!([]));
        db.execute("INSERT INTO client_hwids VALUES (?1)", [&original.1]).unwrap();
        db.execute("INSERT INTO clients (id,email,sub_id) VALUES (9,'shared',?1)", [&original.1]).unwrap();
        delete(&mut db, &binary, "existing", true).unwrap();
        for table in ["client_traffics", "client_hwids"] {
            let count: i64 = db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0)).unwrap();
            assert_eq!(count, 1);
        }
        delete(&mut db, &binary, "shared", false).unwrap();
        let count: i64 = db.query_row("SELECT count(*) FROM client_hwids", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
    }
}
