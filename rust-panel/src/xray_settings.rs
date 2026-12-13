use std::{collections::BTreeSet, error::Error, io};

use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::Value;

const DEFAULT_TEMPLATE: &str = include_str!("../../internal/web/service/config.json");
const DEFAULT_PROBE: &str = "https://www.google.com/generate_204";
const CONFIG_KEYS: [&str; 8] = ["inbounds", "outbounds", "routing", "api", "dns", "log", "policy", "stats"];

pub(crate) fn default_template() -> serde_json::Result<Value> {
    serde_json::from_str(DEFAULT_TEMPLATE)
}

/// Older Go panels could persist the HTTP response wrapper instead of the config.
pub(crate) fn parse_template(raw: &str) -> Result<Value, Box<dyn Error>> {
    let mut value: Value = serde_json::from_str(raw)?;
    for _ in 0..8 {
        if CONFIG_KEYS.iter().any(|key| value.get(key).is_some()) {
            break;
        }
        let Some(inner) = value.as_object_mut().and_then(|object| object.remove("xraySetting")) else {
            break;
        };
        value = match inner {
            Value::String(raw) => serde_json::from_str(&raw)?,
            other => other,
        };
    }
    if !value.is_object() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Expected an Xray template object").into());
    }
    Ok(value)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SettingsResponse {
    xray_setting: Value,
    inbound_tags: Option<Vec<String>>,
    client_reverse_tags: BTreeSet<String>,
    outbound_test_url: String,
}

pub(crate) fn read_settings(db: &mut Connection) -> Result<SettingsResponse, Box<dyn Error>> {
    let tx = db.transaction()?;
    let get_setting = |key| tx.query_row(
        "SELECT value FROM settings WHERE key = ?1 ORDER BY id LIMIT 1",
        [key], |row| row.get::<_, String>(0),
    ).optional();
    let xray_setting = match get_setting("xrayTemplateConfig")? {
        Some(raw) => parse_template(&raw)?,
        None => default_template()?,
    };
    let outbound_test_url = get_setting("xrayOutboundTestUrl")?
        .filter(|value| !value.is_empty()).unwrap_or_else(|| DEFAULT_PROBE.into());

    let mut inbound_tags = Vec::new();
    let mut client_reverse_tags = BTreeSet::new();
    {
        let mut query = tx.prepare(
            "SELECT COALESCE(tag, ''), COALESCE(protocol, ''), COALESCE(settings, '')
             FROM inbounds ORDER BY id",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            inbound_tags.push(row.get(0)?);
            if row.get::<_, String>(1)? != "vless" {
                continue;
            }
            let raw: String = row.get(2)?;
            if let Ok(settings) = serde_json::from_str::<Value>(&raw) {
                for client in settings["clients"].as_array().into_iter().flatten() {
                    if let Some(tag) = client.pointer("/reverse/tag").and_then(Value::as_str) {
                        let tag = tag.trim();
                        if !tag.is_empty() {
                            client_reverse_tags.insert(tag.to_owned());
                        }
                    }
                }
            }
        }
    }
    tx.commit()?;
    let inbound_tags = (!inbound_tags.is_empty()).then_some(inbound_tags);
    Ok(SettingsResponse { xray_setting, inbound_tags, client_reverse_tags, outbound_test_url })
}

#[derive(Serialize)]
pub(crate) struct OutboundTraffic {
    id: i64,
    tag: String,
    up: i64,
    down: i64,
    total: i64,
}

pub(crate) fn read_outbound_traffic(db: &Connection) -> rusqlite::Result<Option<Vec<OutboundTraffic>>> {
    let mut query = db.prepare(
        "SELECT id, COALESCE(tag, ''), COALESCE(up, 0), COALESCE(down, 0), COALESCE(total, 0)
         FROM outbound_traffics ORDER BY id",
    )?;
    let rows = query.query_map([], |row| Ok(OutboundTraffic {
        id: row.get(0)?,
        tag: row.get(1)?,
        up: row.get(2)?,
        down: row.get(3)?,
        total: row.get(4)?,
    }))?;
    let traffic = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((!traffic.is_empty()).then_some(traffic))
}
