use std::{error::Error, fmt::Write, io};

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use sha2::{Digest, Sha256};

use crate::permissions::{Operation, Role};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const SESSION_TTL_SECONDS: i64 = 8 * 60 * 60;
const PASSWORD_COST: u32 = 12;

#[derive(Debug, Eq, PartialEq)]
pub struct Account {
    pub id: i64,
    pub login_slug: String,
    pub username: String,
}

pub struct AccountChange<'a> {
    pub login_slug: &'a str,
    pub username: &'a str,
    pub password: Option<&'a str>,
}

pub fn migrate(db: &mut Connection) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS rust_restricted_owners (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             login_slug TEXT NOT NULL UNIQUE,
             username TEXT NOT NULL UNIQUE,
             password_hash TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS rust_restricted_owner_sessions (
             token_hash BLOB PRIMARY KEY NOT NULL,
             account_id INTEGER NOT NULL,
             expires_at INTEGER NOT NULL,
             FOREIGN KEY (account_id) REFERENCES rust_restricted_owners (id) ON DELETE CASCADE
         );
         CREATE INDEX IF NOT EXISTS rust_restricted_owner_sessions_account
             ON rust_restricted_owner_sessions (account_id);
         CREATE INDEX IF NOT EXISTS rust_restricted_owner_sessions_expiry
             ON rust_restricted_owner_sessions (expires_at);",
    )?;
    tx.commit()?;
    Ok(())
}

fn require_management(actor: Role) -> Result<()> {
    actor
        .authorize(Operation::ManageRestrictedOwners)
        .map_err(|_| io::Error::new(io::ErrorKind::PermissionDenied, "Forbidden"))?;
    Ok(())
}

pub fn list(db: &Connection, actor: Role) -> Result<Vec<Account>> {
    require_management(actor)?;
    let mut query = db.prepare(
        "SELECT id, login_slug, username FROM rust_restricted_owners ORDER BY id",
    )?;
    let accounts = query.query_map([], |row| {
        Ok(Account {
            id: row.get(0)?,
            login_slug: row.get(1)?,
            username: row.get(2)?,
        })
    })?;
    Ok(accounts.collect::<rusqlite::Result<_>>()?)
}

pub fn save(
    db: &mut Connection,
    actor: Role,
    id: Option<i64>,
    change: AccountChange<'_>,
) -> Result<i64> {
    require_management(actor)?;
    let slug = change.login_slug;
    let username = change.username;
    if slug.is_empty()
        || slug.len() > 80
        || !slug.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
        })
    {
        return Err(invalid("Invalid login slug").into());
    }
    if username.is_empty()
        || username.len() > 64
        || username.trim() != username
        || username.chars().any(char::is_control)
    {
        return Err(invalid("Invalid username").into());
    }
    let hash = change
        .password
        .map(|password| -> Result<_> {
            if !(12..=72).contains(&password.len()) || password.contains('\0') {
                return Err(invalid("Password must contain 12-72 bytes with no NUL").into());
            }
            Ok(bcrypt::hash(password, PASSWORD_COST)?)
        })
        .transpose()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = if let Some(id) = id {
        let changed = tx.execute(
            "UPDATE rust_restricted_owners
             SET login_slug = ?1, username = ?2, password_hash = COALESCE(?3, password_hash)
             WHERE id = ?4",
            params![slug, username, hash, id],
        )?;
        if changed != 1 {
            return Err(missing_account().into());
        }
        revoke_sessions(&tx, id)?;
        id
    } else {
        let hash = hash.ok_or_else(|| invalid("Password is required for a new account"))?;
        tx.execute(
            "INSERT INTO rust_restricted_owners (login_slug, username, password_hash)
             VALUES (?1, ?2, ?3)",
            params![slug, username, hash],
        )?;
        tx.last_insert_rowid()
    };
    tx.commit()?;
    Ok(id)
}

pub fn remove(db: &mut Connection, actor: Role, id: i64) -> Result<()> {
    require_management(actor)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    revoke_sessions(&tx, id)?;
    if tx.execute("DELETE FROM rust_restricted_owners WHERE id = ?1", [id])? != 1 {
        return Err(missing_account().into());
    }
    tx.commit()?;
    Ok(())
}

pub fn login(
    db: &mut Connection,
    slug: &str,
    username: &str,
    password: &str,
    now: i64,
) -> Result<Option<String>> {
    if slug.len() > 80 || username.len() > 64 || password.len() > 72 || password.contains('\0') {
        return Ok(None);
    }
    let account: Option<(i64, String)> = db
        .query_row(
            "SELECT id, password_hash FROM rust_restricted_owners
             WHERE login_slug = ?1 AND username = ?2",
            [slug, username],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    // Keep an unknown account on the same password-verification path.
    let hash = account.as_ref().map(|(_, hash)| hash.as_str()).unwrap_or(
        "$2a$12$7EqJtq98hPqEX7fNZaFWoOloIQk3HvmgHc8r.Z6oRjkZMKt4e4PCy",
    );
    if !bcrypt::verify(password, hash)? {
        return Ok(None);
    }
    let Some((id, hash)) = account else {
        return Ok(None);
    };
    let mut random = [0_u8; 32];
    getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
    let mut token = String::with_capacity(64);
    for byte in random {
        write!(&mut token, "{byte:02x}")?;
    }
    let expiry = now.checked_add(SESSION_TTL_SECONDS).ok_or_else(|| invalid("Invalid clock"))?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM rust_restricted_owner_sessions WHERE expires_at <= ?1",
        [now],
    )?;
    // A concurrent edit or deletion may have invalidated the credentials during bcrypt.
    let inserted = tx.execute(
        "INSERT INTO rust_restricted_owner_sessions (token_hash, account_id, expires_at)
         SELECT ?1, id, ?2 FROM rust_restricted_owners
         WHERE id = ?3 AND password_hash = ?4 AND login_slug = ?5 AND username = ?6",
        params![&Sha256::digest(token.as_bytes())[..], expiry, id, hash, slug, username],
    )?;
    tx.commit()?;
    Ok((inserted == 1).then_some(token))
}

pub fn session_account(db: &Connection, token: &str, now: i64) -> Result<Option<i64>> {
    if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT a.id FROM rust_restricted_owner_sessions s
             JOIN rust_restricted_owners a ON a.id = s.account_id
             WHERE s.token_hash = ?1 AND s.expires_at > ?2",
            params![&Sha256::digest(token.as_bytes())[..], now],
            |row| row.get(0),
        )
        .optional()?)
}

pub fn logout(db: &Connection, token: &str) -> Result<()> {
    db.execute(
        "DELETE FROM rust_restricted_owner_sessions WHERE token_hash = ?1",
        [&Sha256::digest(token.as_bytes())[..]],
    )?;
    Ok(())
}

fn revoke_sessions(tx: &Transaction<'_>, account_id: i64) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM rust_restricted_owner_sessions WHERE account_id = ?1",
        [account_id],
    )?;
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn missing_account() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "Restricted owner not found")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_lifecycle_revokes_sessions_and_keeps_existing_tables() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE clients (id INTEGER); INSERT INTO clients VALUES (41);")
            .unwrap();
        migrate(&mut db).unwrap();
        migrate(&mut db).unwrap();

        let password = "test credentials";
        let account = AccountChange {
            login_slug: "owner-login",
            username: "operator",
            password: Some(password),
        };
        assert!(save(&mut db, Role::RestrictedOwner, None, AccountChange {
            login_slug: account.login_slug,
            username: account.username,
            password: account.password,
        }).is_err());
        let id = save(&mut db, Role::Owner, None, account).unwrap();

        let token = login(&mut db, "owner-login", "operator", password, 100)
            .unwrap()
            .unwrap();
        assert_eq!(session_account(&db, &token, 101).unwrap(), Some(id));
        assert_eq!(session_account(&db, &token, 100 + SESSION_TTL_SECONDS).unwrap(), None);
        assert!(list(&db, Role::RestrictedOwner).is_err());
        assert_eq!(list(&db, Role::Owner).unwrap()[0].id, id);

        save(&mut db, Role::Owner, Some(id), AccountChange {
            login_slug: "new-login",
            username: "new-operator",
            password: None,
        }).unwrap();
        assert_eq!(session_account(&db, &token, 102).unwrap(), None);
        let token = login(&mut db, "new-login", "new-operator", password, 103)
            .unwrap()
            .unwrap();
        assert!(remove(&mut db, Role::RestrictedOwner, id).is_err());
        remove(&mut db, Role::Owner, id).unwrap();
        assert_eq!(session_account(&db, &token, 104).unwrap(), None);
        let old_client: i64 = db.query_row("SELECT id FROM clients", [], |row| row.get(0)).unwrap();
        assert_eq!(old_client, 41);
    }
}
