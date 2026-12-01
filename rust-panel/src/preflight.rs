use std::{error::Error, io, path::Path};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;

#[derive(Debug, Eq, PartialEq)]
pub struct Inventory {
    pub owners: u64,
    pub clients: u64,
    pub inbounds: u64,
    pub client_inbound_links: u64,
    pub delegated_admins: u64,
    pub delegated_groups: u64,
    pub delegated_clients: u64,
    pub stored_outbounds: Option<usize>,
    pub stored_routing_rules: Option<usize>,
}

pub fn inspect_sqlite(path: &Path) -> Result<Inventory, Box<dyn Error>> {
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let snapshot = db.transaction()?;
    let inventory = inspect_snapshot(&snapshot)?;
    snapshot.commit()?;
    Ok(inventory)
}

fn inspect_snapshot(db: &Connection) -> Result<Inventory, Box<dyn Error>> {
    let template: Option<String> = db
        .query_row(
            "SELECT value FROM settings WHERE key = 'xrayTemplateConfig' ORDER BY id LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let template: Option<Value> = template.as_deref().map(serde_json::from_str).transpose()?;
    let count = |sql| db.query_row(sql, [], |row| row.get::<_, u64>(0));
    let array_count = |pointer| -> Result<Option<usize>, io::Error> {
        match template.as_ref().and_then(|value| value.pointer(pointer)) {
            None => Ok(None),
            Some(Value::Array(entries)) => Ok(Some(entries.len())),
            Some(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Expected an array in the stored Xray template",
            )),
        }
    };
    if template.as_ref().is_some_and(|value| !value.is_object()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected an object for the stored Xray template",
        )
        .into());
    }

    Ok(Inventory {
        owners: count("SELECT count(*) FROM users")?,
        clients: count("SELECT count(*) FROM clients")?,
        inbounds: count("SELECT count(*) FROM inbounds")?,
        client_inbound_links: count("SELECT count(*) FROM client_inbounds")?,
        delegated_admins: count("SELECT count(*) FROM delegated_admins")?,
        delegated_groups: count("SELECT count(*) FROM delegated_groups")?,
        delegated_clients: count("SELECT count(*) FROM delegated_clients")?,
        stored_outbounds: array_count("/outbounds")?,
        stored_routing_rules: array_count("/routing/rules")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspects_existing_rows_and_stored_xray_template() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE users (id INTEGER);
             CREATE TABLE clients (id INTEGER);
             CREATE TABLE inbounds (id INTEGER);
             CREATE TABLE client_inbounds (client_id INTEGER, inbound_id INTEGER);
             CREATE TABLE delegated_admins (id INTEGER);
             CREATE TABLE delegated_groups (id INTEGER);
             CREATE TABLE delegated_clients (id INTEGER);
             CREATE TABLE settings (id INTEGER, key TEXT, value TEXT);
             INSERT INTO users VALUES (1);
             INSERT INTO clients VALUES (10), (11);
             INSERT INTO inbounds VALUES (5);
             INSERT INTO client_inbounds VALUES (10, 5), (11, 5);
             INSERT INTO delegated_admins VALUES (9);
             INSERT INTO delegated_groups VALUES (2);
             INSERT INTO delegated_clients VALUES (3);",
        )
        .unwrap();
        assert_eq!(inspect_snapshot(&db).unwrap().stored_outbounds, None);

        db.execute(
            "INSERT INTO settings VALUES (1, 'xrayTemplateConfig', ?1)",
            [r#"{"outbounds":[{},{}],"routing":{"rules":[{}]}}"#],
        )
        .unwrap();
        assert_eq!(
            inspect_snapshot(&db).unwrap(),
            Inventory {
                owners: 1,
                clients: 2,
                inbounds: 1,
                client_inbound_links: 2,
                delegated_admins: 1,
                delegated_groups: 1,
                delegated_clients: 1,
                stored_outbounds: Some(2),
                stored_routing_rules: Some(1),
            }
        );
    }
}
