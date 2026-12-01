use std::collections::BTreeMap;

use rusqlite::{Connection, Row};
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
            let mut item = Map::new();
            for &(column, field) in TRAFFIC_INT {
                item.insert(field.into(), row.get::<_, Option<i64>>(column)?.unwrap_or(0).into());
            }
            if let Some((up, down)) = globals.get(&email.to_lowercase()) {
                for (field, global) in [("up", *up), ("down", *down)] {
                    let local = item[field].as_i64().unwrap_or_default();
                    item.insert(field.into(), local.max(global).into());
                }
            }
            item.insert("enable".into(), row.get::<_, Option<bool>>("enable")?.unwrap_or(false).into());
            item.insert("email".into(), email.clone().into());
            item.insert("uuid".into(), "".into());
            item.insert("subId".into(), "".into());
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

fn global_usage(db: &Connection, now_ms: i64) -> rusqlite::Result<BTreeMap<String, (i64, i64)>> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'client_global_traffics')",
        [], |row| row.get(0),
    )?;
    let mut usage: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    if !exists {
        return Ok(usage);
    }
    let mut query = db.prepare(
        "SELECT g.email, COALESCE(g.up, 0), COALESCE(g.down, 0) FROM client_global_traffics AS g
         INNER JOIN clients AS c ON c.email = g.email WHERE g.updated_at >= ?1",
    )?;
    let mut rows = query.query([now_ms.saturating_sub(24 * 60 * 60 * 1000)])?;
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
             CREATE TABLE client_inbounds (client_id INTEGER, inbound_id INTEGER);
             CREATE TABLE client_traffics ({}, email TEXT, enable BOOLEAN);
             CREATE TABLE client_global_traffics (email TEXT, up INTEGER, down INTEGER, updated_at INTEGER);",
             columns(CLIENT_TEXT, "TEXT"), columns(CLIENT_INT, "INTEGER"), columns(TRAFFIC_INT, "INTEGER"),
        )).unwrap();
        assert!(list(&mut db, 100000000).unwrap().is_empty());
        db.execute_batch(
            r#"INSERT INTO clients (id,email,sub_id,total_gb,enable,reverse,wg_keep_alive,wg_keep_alive_range,client_host_rule_ids)
                 VALUES (9,'first','shared-id',9007199254740993,1,'{"tag":"reverse"}',0,'20-30','[11]'),
                        (11,'second','shared-id',0,0,'legacy',25,'10-20','null');
             INSERT INTO client_inbounds VALUES (9,12), (9,3);
             INSERT INTO client_traffics (id,email,up,down,enable) VALUES (10,'first',50,70,1);
             INSERT INTO client_global_traffics VALUES ('first',150,15,100000000), ('first',999,999,1);"#
        ).unwrap();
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
    }
}
