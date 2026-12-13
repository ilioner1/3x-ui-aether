//! Quota decisions for all native listeners use one bounded SQLite writer.
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use std::{
    io,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone)]
pub struct Meter(mpsc::Sender<Charge>);

pub struct Account {
    pub email: String,
    pub inbound: String,
    pub credential: [u8; 32],
    pub vless: bool,
}

struct Charge {
    account: Arc<Account>,
    upload: bool,
    bytes: usize,
    reply: oneshot::Sender<usize>,
}

impl Meter {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(io::Error::other)?;
        db.busy_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?;
        db.prepare(USAGE).map_err(io::Error::other)?;
        let (sender, mut receiver) = mpsc::channel::<Charge>(512);
        std::thread::Builder::new()
            .name("quota-writer".into())
            .spawn(move || {
                while let Some(first) = receiver.blocking_recv() {
                    let mut batch = vec![first];
                    while batch.len() < 128 {
                        let Ok(next) = receiver.try_recv() else { break };
                        batch.push(next);
                    }
                    let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate)
                    else {
                        continue;
                    };
                    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
                        continue;
                    };
                    let mut results = Vec::new();
                    for request in &batch {
                        if request.reply.is_closed() {
                            results.push(0);
                            continue;
                        }
                        let Ok(n) = account_bytes(&tx, request, now.as_millis() as i64) else {
                            break;
                        };
                        results.push(n);
                    }
                    // Dropping the replies denies the entire batch if any statement fails.
                    if results.len() == batch.len() && tx.commit().is_ok() {
                        for (request, n) in batch.into_iter().zip(results) {
                            let _ = request.reply.send(n);
                        }
                    }
                }
            })?;
        Ok(Self(sender))
    }

    pub async fn admit(
        &self,
        account: &Arc<Account>,
        upload: bool,
        bytes: usize,
    ) -> io::Result<usize> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(Charge {
                account: account.clone(),
                upload,
                bytes,
                reply,
            })
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        match result.await {
            Ok(n) if n > 0 => Ok(n),
            _ => Err(io::ErrorKind::PermissionDenied.into()),
        }
    }
}

const USAGE: &str = "
SELECT c.total_gb, t.total, COALESCE(t.up,0), COALESCE(t.down,0),
       COALESCE((SELECT MAX(up) FROM client_global_traffics WHERE email=c.email AND updated_at>=?4),0),
       COALESCE((SELECT MAX(down) FROM client_global_traffics WHERE email=c.email AND updated_at>=?4),0),
       COALESCE(c.uuid,''), COALESCE(c.password,''), i.id, t.id, COALESCE(i.total,0),
       COALESCE(i.up,0), COALESCE(i.down,0), d.id, a.id, a.quota_bytes, a.used_bytes, d.used_bytes
FROM clients c JOIN client_inbounds ci ON ci.client_id=c.id
JOIN inbounds i ON i.id=ci.inbound_id JOIN client_traffics t ON t.email=c.email
LEFT JOIN delegated_clients d ON d.client_id=c.id OR (d.client_id IS NULL AND d.initial_email=c.email)
LEFT JOIN delegated_admins a ON a.id=d.admin_id
WHERE c.email=?1 AND i.tag=?2 AND c.enable=1 AND t.enable=1 AND i.enable=1
AND (COALESCE(c.expiry_time,0)<=0 OR c.expiry_time>?3)
AND (COALESCE(t.expiry_time,0)<=0 OR t.expiry_time>?3)
AND (COALESCE(i.expiry_time,0)<=0 OR i.expiry_time>?3)
AND (d.id IS NULL OR (a.enabled=1 AND a.used_bytes>=0 AND a.used_bytes<a.quota_bytes
    AND d.used_bytes>=0 AND EXISTS (SELECT 1 FROM delegated_inbound_grants g
        WHERE g.group_id=a.group_id AND g.inbound_id=i.id)))";

fn account_bytes(db: &Transaction<'_>, request: &Charge, now: i64) -> rusqlite::Result<usize> {
    use sha2::{Digest, Sha256};
    let account = &request.account;
    let mut stmt = db.prepare_cached(USAGE)?;
    let mut rows = stmt.query(rusqlite::params![
        account.email,
        account.inbound,
        now,
        now - 86_400_000
    ])?;
    let Some(row) = rows.next()? else {
        return Ok(0);
    };
    let value = |index: usize| {
        row.get::<_, Option<i64>>(index)
            .map(|n| n.unwrap_or(0).max(0))
    };
    let key: String = row.get(if account.vless { 6 } else { 7 })?;
    if <[u8; 32]>::from(Sha256::digest(key.as_bytes())) != account.credential {
        return Ok(0);
    }
    let used = value(2)?
        .max(value(4)?)
        .saturating_add(value(3)?.max(value(5)?));
    let inbound_used = value(11)?.saturating_add(value(12)?);
    let mut allowed = request.bytes.max(1) as i64;
    for (limit, current) in [
        (value(0)?, used),
        (value(1)?, used),
        (value(10)?, inbound_used),
    ] {
        if limit > 0 {
            allowed = allowed.min(limit.saturating_sub(current));
        }
    }
    let ledger = row.get::<_, Option<i64>>(13)?;
    let admin = value(14)?;
    if ledger.is_some() {
        allowed = allowed.min(value(15)?.saturating_sub(value(16)?));
        allowed = allowed.min(i64::MAX - value(17)?);
    }
    let inbound = value(8)?;
    let traffic = value(9)?;
    if allowed <= 0 || rows.next()?.is_some() {
        return Ok(0);
    }
    if request.bytes == 0 {
        return Ok(1);
    }
    if let Some(id) = ledger {
        if db.execute(
            "UPDATE delegated_clients SET used_bytes=used_bytes+?1 WHERE id=?2",
            (allowed, id),
        )? != 1
            || db.execute(
                "UPDATE delegated_admins SET used_bytes=used_bytes+?1 WHERE id=?2",
                (allowed, admin),
            )? != 1
        {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
    }
    let (up, down) = if request.upload {
        (allowed, 0)
    } else {
        (0, allowed)
    };
    db.execute("UPDATE client_traffics SET up=COALESCE(up,0)+?1,down=COALESCE(down,0)+?2,last_online=?3 WHERE id=?4",(up,down,now,traffic))?;
    db.execute(
        "UPDATE inbounds SET up=COALESCE(up,0)+?1,down=COALESCE(down,0)+?2 WHERE id=?3",
        (up, down, inbound),
    )?;
    Ok(allowed as usize)
}
