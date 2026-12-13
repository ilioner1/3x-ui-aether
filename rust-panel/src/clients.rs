use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, Row};
use serde_json::{json, Map, Value};

// The legacy JSON model intentionally excludes SQLite's internal sync metadata.
const CLIENT_TEXT: &[(&str, &str)] = &[
    ("email", "email"), ("sub_id", "subId"), ("uuid", "uuid"),
    ("password", "password"), ("auth", "auth"), ("flow", "flow"),
    ("security", "security"), ("wg_private_key", "privateKey"),
    ("wg_public_key", "publicKey"), ("wg_allowed_ips", "allowedIPs"),
    ("wg_pre_shared_key", "preSharedKey"), ("wg_forwarded_ports", "forwardedPorts"),
    ("secret", "secret"), ("ad_tag", "adTag"), ("group_name", "group"),
    ("comment", "comment"), ("traffic_reset", "trafficReset"),
];
const CLIENT_INT: &[(&str, &str)] = &[
    ("id", "id"), ("limit_ip", "limitIp"), ("limit_hwid", "limitHwid"),
    ("total_gb", "totalGB"), ("expiry_time", "expiryTime"), ("tg_id", "tgId"),
    ("reset", "reset"), ("reset_day", "resetDay"), ("reset_weekday", "resetWeekday"),
    ("reset_max", "resetMax"), ("traffic_reset_day", "trafficResetDay"),
    ("created_at", "createdAt"), ("updated_at", "updatedAt"),
];
const TRAFFIC_INT: &[(&str, &str)] = &[
    ("id", "id"), ("inbound_id", "inboundId"), ("up", "up"), ("down", "down"),
    ("expiry_time", "expiryTime"), ("total", "total"), ("reset", "reset"),
    ("reset_day", "resetDay"), ("reset_weekday", "resetWeekday"),
    ("reset_max", "resetMax"), ("reset_count", "resetCount"),
    ("last_online", "lastOnline"), ("last_sub_fetch", "lastSubFetch"),
];

pub(crate) fn export(db: &mut Connection) -> rusqlite::Result<Vec<Value>> {
    let tx = db.transaction()?;
    let records = {
        let mut query = tx.prepare("SELECT * FROM clients ORDER BY id")?;
        let rows = query.query_map([], |row| {
            let (id, email, mut record) = client(row)?;
            let range = row.get::<_, Option<String>>("wg_keep_alive_range")?.unwrap_or_default();
            if range.is_empty() && record.get("keepAlive").and_then(Value::as_i64) == Some(0) {
                record.remove("keepAlive");
            }
            Ok((id, email, record))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut attachments = BTreeMap::<i64, Vec<i64>>::new();
    let mut flows = BTreeMap::<i64, String>::new();
    {
        let mut query = tx.prepare(
            "SELECT client_id,inbound_id,COALESCE(flow_override,'')
             FROM client_inbounds ORDER BY client_id,inbound_id",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let client_id = row.get(0)?;
            attachments.entry(client_id).or_default().push(row.get(1)?);
            let flow: String = row.get(2)?;
            if !flow.is_empty() {
                flows.entry(client_id).or_insert(flow);
            }
        }
    }
    let mut traffic = BTreeMap::new();
    {
        let mut query = tx.prepare(
            "SELECT email,COALESCE(up,0),COALESCE(down,0),COALESCE(reset_count,0),
                    COALESCE(last_online,0),COALESCE(last_sub_fetch,0)
             FROM client_traffics WHERE email<>''",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let mut item = Map::new();
            for (index, key) in ["up", "down", "resetCount", "lastOnline", "lastSubFetch"].into_iter().enumerate() {
                let value: i64 = row.get(index + 1)?;
                if index < 3 || value != 0 {
                    item.insert(key.to_owned(), value.into());
                }
            }
            traffic.insert(row.get::<_, String>(0)?, item);
        }
    }

    let result = records.into_iter().map(|(id, email, mut record)| {
        record.remove("id");
        if let Some(uuid) = record.remove("uuid") {
            record.insert("id".into(), uuid);
        }
        if let Some(flow) = flows.remove(&id) {
            record.insert("flow".into(), flow.into());
        }
        for (api, portable) in [("createdAt", "created_at"), ("updatedAt", "updated_at")] {
            if let Some(value) = record.remove(api).filter(|value| value.as_i64() != Some(0)) {
                record.insert(portable.into(), value);
            }
        }
        let addresses = record.remove("allowedIPs").and_then(|value| value.as_str().map(|value| {
            value.split(',').map(str::trim).filter(|address| !address.is_empty())
                .map(str::to_owned).collect::<Vec<_>>()
        })).unwrap_or_default();
        if !addresses.is_empty() {
            record.insert("allowedIPs".into(), json!(addresses));
        }
        for key in ["id", "password", "auth", "flow", "privateKey", "publicKey",
                    "preSharedKey", "forwardedPorts", "secret", "adTag", "group", "trafficReset"] {
            if record.get(key).and_then(Value::as_str) == Some("") {
                record.remove(key);
            }
        }
        if record.get("trafficResetDay").and_then(Value::as_i64) == Some(0) {
            record.remove("trafficResetDay");
        }
        if let Some(Value::Object(reverse)) = record.remove("reverse") {
            match reverse.get("tag") {
                Some(Value::String(tag)) => { record.insert("reverse".into(), json!({"tag": tag})); }
                None | Some(Value::Null) => { record.insert("reverse".into(), json!({"tag": ""})); }
                _ => {}
            }
        }
        let mut item = json!({"client": record, "inboundIds": attachments.remove(&id)});
        if let Some(counters) = traffic.remove(&email) {
            item["traffic"] = Value::Object(counters);
        }
        item
    }).collect();
    tx.commit()?;
    Ok(result)
}

pub(crate) fn list(db: &mut Connection, now_ms: i64) -> rusqlite::Result<Vec<Value>> {
    let tx = db.transaction()?;
    let clients = {
        let mut query = tx.prepare("SELECT * FROM clients ORDER BY id")?;
        let rows = query.query_map([], client)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if clients.is_empty() {
        return Ok(Vec::new());
    }
    let mut attachments: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    {
        let mut query = tx.prepare(
            "SELECT client_id, inbound_id FROM client_inbounds ORDER BY client_id, inbound_id",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            attachments.entry(row.get(0)?).or_default().push(row.get(1)?);
        }
    }

    let globals = global_usage(&tx, now_ms)?;
    let mut traffic = BTreeMap::new();
    {
        let mut query = tx.prepare(
            "SELECT t.* FROM client_traffics AS t
             INNER JOIN clients AS c ON c.email = t.email WHERE t.email <> ''",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let email: String = row.get("email")?;
            let item = traffic_record(row, &email, globals.get(&email.to_lowercase()))?;
            traffic.insert(email, Value::Object(item));
        }
    }

    let result = clients.into_iter().map(|(id, email, mut item)| {
        item.insert("inboundIds".into(), json!(attachments.remove(&id)));
        if let Some(stats) = traffic.remove(&email) {
            item.insert("traffic".into(), stats);
        }
        Value::Object(item)
    }).collect();
    tx.commit()?;
    Ok(result)
}

fn traffic_record(row: &Row<'_>, email: &str, global_usage: Option<&(i64, i64)>) -> rusqlite::Result<Map<String, Value>> {
    let mut item = Map::new();
    for &(column, field) in TRAFFIC_INT {
        item.insert(field.into(), row.get::<_, Option<i64>>(column)?.unwrap_or(0).into());
    }
    if let Some((up, down)) = global_usage {
        for (field, global) in [("up", *up), ("down", *down)] {
            let local = item[field].as_i64().unwrap_or_default();
            item.insert(field.into(), local.max(global).into());
        }
    }
    item.insert("enable".into(), row.get::<_, Option<bool>>("enable")?.unwrap_or(false).into());
    item.insert("email".into(), email.into());
    item.insert("uuid".into(), "".into());
    item.insert("subId".into(), "".into());
    Ok(item)
}

pub(crate) fn traffic_by_email(db: &mut Connection, email: &str, now_ms: i64) -> rusqlite::Result<Option<Value>> {
    let tx = db.transaction()?;
    let usage = usage_for_email(&tx, email, now_ms)?;
    let record = tx.query_row(
        "SELECT t.*, c.uuid AS client_uuid, c.sub_id AS client_sub_id
         FROM client_traffics AS t JOIN clients AS c ON c.email = t.email
         WHERE t.email = ?1 ORDER BY t.id LIMIT 1",
        [email],
        |row| {
            let mut item = traffic_record(row, email, Some(&usage))?;
            for (key, column) in [("uuid", "client_uuid"), ("subId", "client_sub_id")] {
                item.insert(key.into(), row.get::<_, Option<String>>(column)?.unwrap_or_default().into());
            }
            Ok(Value::Object(item))
        },
    ).optional()?;
    tx.commit()?;
    Ok(record)
}

fn global_usage(db: &Connection, now_ms: i64) -> rusqlite::Result<BTreeMap<String, (i64, i64)>> {
    let mut usage: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    if !has_global_usage(db)? {
        return Ok(usage);
    }
    let mut query = db.prepare(
        "SELECT g.email, COALESCE(g.up, 0), COALESCE(g.down, 0) FROM client_global_traffics AS g
         INNER JOIN clients AS c ON c.email = g.email WHERE g.updated_at >= ?1",
    )?;
    let mut rows = query.query([global_usage_cutoff(now_ms)])?;
    while let Some(row) = rows.next()? {
        let email: String = row.get(0)?;
        let up: i64 = row.get(1)?;
        let down: i64 = row.get(2)?;
        usage.entry(email.to_lowercase())
            .and_modify(|saved| *saved = (saved.0.max(up), saved.1.max(down)))
            .or_insert((up, down));
    }
    Ok(usage)
}

fn has_global_usage(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'client_global_traffics')",
        [], |row| row.get(0),
    )
}

fn global_usage_cutoff(now_ms: i64) -> i64 {
    now_ms.saturating_sub(24 * 60 * 60 * 1000)
}

pub(crate) enum Lookup {
    Email(String),
    Subscription(String),
    Telegram(i64),
}

pub(crate) fn details(
    db: &mut Connection, lookup: Lookup, now_ms: i64,
) -> Result<Option<Value>, Box<dyn std::error::Error>> {
    let tx = db.transaction()?;
    let (column, value, single) = match lookup {
        Lookup::Email(email) => ("email", rusqlite::types::Value::Text(email), true),
        Lookup::Subscription(id) => ("sub_id", rusqlite::types::Value::Text(id), false),
        Lookup::Telegram(id) => ("tg_id", rusqlite::types::Value::Integer(id), false),
    };
    let records = {
        let mut query = tx.prepare(&format!("SELECT * FROM clients WHERE {column} = ?1 ORDER BY id"))?;
        let rows = query.query_map([value], client)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut result = Vec::with_capacity(records.len());
    for (id, email, mut record) in records {
        let mut attached = tx.prepare(
            "SELECT ci.inbound_id, ci.flow_override, i.protocol, i.settings
             FROM client_inbounds AS ci LEFT JOIN inbounds AS i ON i.id = ci.inbound_id
             WHERE ci.client_id = ?1 ORDER BY ci.inbound_id",
        )?;
        let mut rows = attached.query([id])?;
        let mut inbound_ids = Vec::<i64>::new();
        let mut tunnel_addresses = BTreeMap::new();
        let mut flow = String::new();
        while let Some(row) = rows.next()? {
            let inbound_id: i64 = row.get(0)?;
            inbound_ids.push(inbound_id);
            if flow.is_empty() {
                flow = row.get::<_, Option<String>>(1)?.unwrap_or_default();
            }
            if matches!(row.get::<_, Option<String>>(2)?.as_deref(), Some("wireguard" | "amneziawg")) {
                let raw: String = row.get::<_, Option<String>>(3)?.unwrap_or_default();
                if let Some(addresses) = tunnel_addresses_for_client(&raw, &email)? {
                    tunnel_addresses.insert(inbound_id, addresses);
                }
            }
        }
        record.insert("flow".into(), flow.into());

        let used = tx.query_row(
            "SELECT COALESCE(up, 0), COALESCE(down, 0) FROM client_traffics
             WHERE email = ?1 ORDER BY id LIMIT 1",
            [&email],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        ).optional()?;
        let global = usage_for_email(&tx, &email, now_ms)?;
        let used = used.map(|(up, down)| up.max(global.0).saturating_add(down.max(global.1))).unwrap_or(0);
        result.push(json!({
            "client": record, "inboundIds": (!inbound_ids.is_empty()).then_some(inbound_ids),
            "externalLinks": external_links(&tx, id)?, "usedTraffic": used,
            "tunnelAllowedIPs": tunnel_addresses,
        }));
    }
    tx.commit()?;
    if single || result.is_empty() {
        Ok(result.into_iter().next())
    } else {
        Ok(Some(Value::Array(result)))
    }
}

fn tunnel_addresses_for_client(raw: &str, email: &str) -> serde_json::Result<Option<String>> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let settings: Value = serde_json::from_str(raw)?;
    for item in settings["clients"].as_array().into_iter().flatten() {
        if item["email"].as_str().is_some_and(|candidate| candidate.to_lowercase() == email.to_lowercase()) {
            let addresses = item["allowedIPs"].as_array().into_iter().flatten().filter_map(Value::as_str)
                .collect::<Vec<_>>().join(",");
            return Ok(Some(addresses));
        }
    }
    Ok(None)
}

fn external_links(db: &Connection, client_id: i64) -> rusqlite::Result<Option<Vec<Value>>> {
    let mut query = db.prepare(
        "SELECT id, client_id, COALESCE(kind, ''), COALESCE(value, ''), COALESCE(remark, ''),
                enable, COALESCE(expiry_time, 0), COALESCE(name_prefix, ''), COALESCE(last_fetch_at, 0),
                COALESCE(last_fetch_error, ''), COALESCE(sort_index, 0), COALESCE(created_at, 0)
         FROM client_external_links WHERE client_id = ?1 ORDER BY sort_index, id",
    )?;
    let rows = query.query_map([client_id], |row| Ok(json!({
        "id": row.get::<_, i64>(0)?, "clientId": row.get::<_, i64>(1)?,
        "kind": row.get::<_, String>(2)?, "value": row.get::<_, String>(3)?,
        "remark": row.get::<_, String>(4)?, "enable": row.get::<_, Option<bool>>(5)?,
        "expiryTime": row.get::<_, i64>(6)?, "namePrefix": row.get::<_, String>(7)?,
        "lastFetchAt": row.get::<_, i64>(8)?, "lastFetchError": row.get::<_, String>(9)?,
        "sortIndex": row.get::<_, i64>(10)?, "createdAt": row.get::<_, i64>(11)?,
    })))?;
    let links = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((!links.is_empty()).then_some(links))
}

fn usage_for_email(db: &Connection, email: &str, now_ms: i64) -> rusqlite::Result<(i64, i64)> {
    if !has_global_usage(db)? {
        return Ok((0, 0));
    }
    db.query_row(
        "SELECT COALESCE(MAX(up), 0), COALESCE(MAX(down), 0)
         FROM client_global_traffics WHERE email = ?1 AND updated_at >= ?2",
        (email, global_usage_cutoff(now_ms)),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

fn client(row: &Row<'_>) -> rusqlite::Result<(i64, String, Map<String, Value>)> {
    let id: i64 = row.get("id")?;
    let email: String = row.get("email")?;
    let mut item = Map::new();
    for &(column, field) in CLIENT_TEXT {
        item.insert(field.into(), row.get::<_, Option<String>>(column)?.unwrap_or_default().into());
    }
    for &(column, field) in CLIENT_INT {
        item.insert(field.into(), row.get::<_, Option<i64>>(column)?.unwrap_or(0).into());
    }
    item.insert("enable".into(), row.get::<_, Option<bool>>("enable")?.unwrap_or(false).into());
    let reverse = row.get::<_, Option<String>>("reverse")?.unwrap_or_default();
    let raw = reverse.trim();
    let reverse = if raw.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(raw).unwrap_or_else(|_| reverse.into())
    };
    item.insert("reverse".into(), reverse);

    if let Some(raw) = row.get::<_, Option<String>>("client_host_rule_ids")?.filter(|value| !value.is_empty()) {
        let ids: Option<Vec<i64>> = serde_json::from_str(&raw).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                row.as_ref().column_index("client_host_rule_ids").unwrap_or(0),
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        if let Some(ids) = ids.filter(|ids| !ids.is_empty()) {
            item.insert("clientHostRuleIds".into(), json!(ids));
        }
    }
    let legacy_keep_alive = row.get::<_, Option<i64>>("wg_keep_alive")?.unwrap_or(0);
    let ranged_keep_alive = row.get::<_, Option<String>>("wg_keep_alive_range")?.unwrap_or_default();
    let keep_alive = if legacy_keep_alive != 0 || ranged_keep_alive.is_empty() {
        legacy_keep_alive.into()
    } else {
        ranged_keep_alive.parse::<i64>().map_or_else(|_| ranged_keep_alive.into(), Value::from)
    };
    item.insert("keepAlive".into(), keep_alive);
    Ok((id, email, item))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_existing_clients_and_keeps_stored_subscription_ids_and_traffic() {
        let mut db = Connection::open_in_memory().unwrap();
        let columns = |fields: &[(&str, &str)], data_type| {
            fields.iter().map(|(name, _)| format!("{name} {data_type}")).collect::<Vec<_>>().join(", ")
        };
        db.execute_batch(&format!(
            "CREATE TABLE clients ({}, {}, enable BOOLEAN, reverse TEXT,
                client_host_rule_ids TEXT, wg_keep_alive INTEGER, wg_keep_alive_range TEXT);
             CREATE TABLE client_inbounds (client_id INTEGER, inbound_id INTEGER, flow_override TEXT);
             CREATE TABLE inbounds (id INTEGER, protocol TEXT, settings TEXT);
             CREATE TABLE client_external_links (id INTEGER, client_id INTEGER, kind TEXT, value TEXT,
                 remark TEXT, enable BOOLEAN, expiry_time INTEGER, name_prefix TEXT, last_fetch_at INTEGER,
                 last_fetch_error TEXT, sort_index INTEGER, created_at INTEGER);
             CREATE TABLE client_traffics ({}, email TEXT, enable BOOLEAN);
             CREATE TABLE client_global_traffics (email TEXT, up INTEGER, down INTEGER, updated_at INTEGER);",
             columns(CLIENT_TEXT, "TEXT"), columns(CLIENT_INT, "INTEGER"), columns(TRAFFIC_INT, "INTEGER"),
        )).unwrap();
        assert!(list(&mut db, 100000000).unwrap().is_empty());
        db.execute_batch(
            r#"INSERT INTO clients (id,email,sub_id,total_gb,enable,reverse,wg_keep_alive,wg_keep_alive_range,client_host_rule_ids)
                 VALUES (9,'first','shared-id',9007199254740993,1,'{"tag":"reverse"}',0,'20-30','[11]'),
                        (11,'second','shared-id',0,0,'legacy',25,'10-20','null');
             INSERT INTO client_inbounds VALUES (9,12,''), (9,3,'xtls-rprx-vision');
             INSERT INTO inbounds VALUES (12,'wireguard','{"clients":[{"email":"FIRST","allowedIPs":["10.0.0.5/32"]}]}');
             INSERT INTO client_external_links (id,client_id,kind,value,enable,sort_index)
                 VALUES (5,9,'subscription','https://example.test/keep',1,2),
                        (6,9,'link','vless://existing',1,1);
             INSERT INTO client_traffics (id,email,up,down,enable) VALUES (10,'first',50,70,1);
             INSERT INTO client_global_traffics VALUES ('first',150,15,100000000), ('first',999,999,1);"#
        ).unwrap();
        let stats = traffic_by_email(&mut db, "first", 100000000).unwrap().unwrap();
        assert_eq!(stats["up"], 150);
        assert_eq!(stats["down"], 70);
        assert_eq!(stats["subId"], "shared-id");
        assert!(traffic_by_email(&mut db, "second", 100000000).unwrap().is_none());
        let clients = list(&mut db, 100000000).unwrap();
        assert_eq!(clients[0]["subId"], "shared-id");
        assert_eq!(clients[1]["subId"], "shared-id");
        assert_eq!(clients[0]["totalGB"], 9007199254740993_i64);
        assert_eq!(clients[0]["reverse"]["tag"], "reverse");
        assert_eq!(clients[1]["reverse"], "legacy");
        assert_eq!(clients[0]["clientHostRuleIds"], json!([11]));
        assert_eq!(clients[0]["keepAlive"], "20-30");
        assert_eq!(clients[1]["keepAlive"], 25);
        assert_eq!(clients[0]["inboundIds"], json!([3,12]));
        assert_eq!(clients[1]["inboundIds"], Value::Null);
        assert_eq!(clients[0]["traffic"]["up"], 150);
        assert_eq!(clients[0]["traffic"]["down"], 70);
        assert!(clients[1].get("traffic").is_none());

        let detail = details(&mut db, Lookup::Email("first".into()), 100000000).unwrap().unwrap();
        assert_eq!(detail["inboundIds"], json!([3,12]));
        assert_eq!(detail["client"]["flow"], "xtls-rprx-vision");
        assert_eq!(detail["externalLinks"][0]["id"], 6);
        assert_eq!(detail["externalLinks"][1]["value"], "https://example.test/keep");
        assert_eq!(detail["usedTraffic"], 220);
        assert_eq!(detail["tunnelAllowedIPs"]["12"], "10.0.0.5/32");
        let matches = details(&mut db, Lookup::Subscription("shared-id".into()), 100000000).unwrap().unwrap();
        assert_eq!(matches.as_array().unwrap().len(), 2);
        assert_eq!(matches[1]["client"]["email"], "second");
        assert!(details(&mut db, Lookup::Telegram(1), 100000000).unwrap().is_none());
    }
}
