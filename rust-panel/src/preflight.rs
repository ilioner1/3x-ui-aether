use std::{collections::BTreeMap, error::Error, io, path::Path};

use rusqlite::{types::ValueRef, Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};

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

#[derive(Debug, Eq, PartialEq)]
pub enum DataDifference {
    MissingTable(String),
    MissingColumn { table: String, column: String },
    ChangedRows(String),
}

/// Verify that the values in every legacy SQLite table survive a staged upgrade.
/// New tables or columns may be present in the upgraded database.
pub fn compare_sqlite(before: &Path, after: &Path) -> rusqlite::Result<Vec<DataDifference>> {
    let mut before = Connection::open_with_flags(before, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut after = Connection::open_with_flags(after, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let before = before.transaction()?;
    let after = after.transaction()?;
    let mut differences = Vec::new();
    let previous_tables = tables(&before)?;
    let updated_tables = tables(&after)?;
    for (table, previous_columns) in previous_tables {
        let Some(updated_columns) = updated_tables.get(&table) else {
            differences.push(DataDifference::MissingTable(table));
            continue;
        };
        let mut missing = false;
        for column in &previous_columns {
            if !updated_columns.contains(column) {
                differences.push(DataDifference::MissingColumn {
                    table: table.clone(),
                    column: column.clone(),
                });
                missing = true;
            }
        }
        if !missing
            && row_fingerprints(&before, &table, &previous_columns)?
                != row_fingerprints(&after, &table, &previous_columns)?
        {
            differences.push(DataDifference::ChangedRows(table));
        }
    }
    Ok(differences)
}

fn tables(db: &Connection) -> rusqlite::Result<BTreeMap<String, Vec<String>>> {
    let mut statement = db.prepare(
        "SELECT name FROM main.sqlite_schema WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
    )?;
    let names = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut tables = BTreeMap::new();
    for name in names {
        let name = name?;
        let columns = db.prepare(&format!("SELECT * FROM main.{} LIMIT 0", identifier(&name)))?
            .column_names().into_iter().map(str::to_owned).collect();
        tables.insert(name, columns);
    }
    Ok(tables)
}

fn row_fingerprints(
    db: &Connection,
    table: &str,
    columns: &[String],
) -> rusqlite::Result<BTreeMap<[u8; 32], u64>> {
    let projection = columns.iter().map(|column| identifier(column)).collect::<Vec<_>>().join(", ");
    let mut statement = db.prepare(&format!("SELECT {projection} FROM main.{}", identifier(table)))?;
    let mut rows = statement.query([])?;
    let mut fingerprints = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let mut hash = Sha256::new();
        for index in 0..columns.len() {
            match row.get_ref(index)? {
                ValueRef::Null => hash.update([0]),
                ValueRef::Integer(value) => {
                    hash.update([1]);
                    hash.update(value.to_le_bytes());
                }
                ValueRef::Real(value) => {
                    hash.update([2]);
                    hash.update(value.to_bits().to_le_bytes());
                }
                value @ (ValueRef::Text(_) | ValueRef::Blob(_)) => {
                    let (kind, bytes) = match value {
                        ValueRef::Text(bytes) => (3, bytes),
                        ValueRef::Blob(bytes) => (4, bytes),
                        _ => unreachable!(),
                    };
                    hash.update([kind]);
                    hash.update((bytes.len() as u64).to_le_bytes());
                    hash.update(bytes);
                }
            }
        }
        *fingerprints.entry(hash.finalize().into()).or_default() += 1;
    }
    Ok(fingerprints)
}

fn identifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_exact_legacy_values_and_allows_additive_schema() {
        let dir = tempfile::tempdir().unwrap();
        let before = dir.path().join("before.db");
        let after = dir.path().join("after.db");
        let db = Connection::open(&before).unwrap();
        db.execute_batch(
            "CREATE TABLE clients (id INTEGER, sub_id TEXT, quota INTEGER);
             CREATE TABLE settings (key TEXT, value TEXT);
             INSERT INTO clients VALUES (4, 'existing-link', 200);
             INSERT INTO clients VALUES (7, 'other-link', 100);
             INSERT INTO settings VALUES ('xrayTemplateConfig', '{}');",
        ).unwrap();
        drop(db);
        std::fs::copy(&before, &after).unwrap();
        let db = Connection::open(&after).unwrap();
        db.execute_batch(
            "CREATE TABLE rust_restricted_owners (id INTEGER PRIMARY KEY);
             ALTER TABLE clients ADD COLUMN added_by_upgrade TEXT;",
        ).unwrap();
        assert!(compare_sqlite(&before, &after).unwrap().is_empty());
        db.execute_batch("UPDATE clients SET sub_id = 'changed-link' WHERE id = 4;
                          DROP TABLE settings;").unwrap();
        assert_eq!(compare_sqlite(&before, &after).unwrap(), [
            DataDifference::ChangedRows("clients".into()),
            DataDifference::MissingTable("settings".into()),
        ]);
    }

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
