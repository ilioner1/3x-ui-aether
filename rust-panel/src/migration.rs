use std::{
    error::Error,
    io,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use rusqlite::{backup::{Backup, StepResult}, Connection, OpenFlags};
use tempfile::{NamedTempFile, TempDir};

use crate::{preflight, restricted_owner};

fn copy_database(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
    let source = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut destination = Connection::open(destination)?;
    destination.busy_timeout(Duration::from_secs(2))?;
    let started = Instant::now();
    let backup = Backup::new(&source, &mut destination)?;
    loop {
        if started.elapsed() > Duration::from_secs(30) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "SQLite snapshot timed out").into());
        }
        match backup.step(128)? {
            StepResult::Done => return Ok(()),
            StepResult::More => {},
            _ => thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Produce an independently verified upgrade candidate without touching the service or source.
/// Compare against the same snapshot used for migration, even if the source remains active.
pub fn stage_sqlite(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
    let directory = destination.parent().filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let baseline_dir = TempDir::new_in(directory)?;
    let baseline = baseline_dir.path().join("x-ui.db");
    copy_database(source, &baseline)?;
    preflight::inspect_sqlite(&baseline)?;

    let candidate = NamedTempFile::new_in(directory)?;
    copy_database(&baseline, candidate.path())?;
    {
        let mut db = Connection::open(candidate.path())?;
        restricted_owner::migrate(&mut db)?;
        let result: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if result != "ok" {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Staged SQLite integrity check failed").into());
        }
    }

    let differences = preflight::compare_sqlite(&baseline, candidate.path())?;
    if !differences.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("Staged upgrade changed legacy SQLite data: {differences:?}")).into());
    }
    candidate.as_file().sync_all()?;
    candidate.persist_noclobber(destination)?;
    Ok(())
}

pub(crate) fn stage_preview_sqlite(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
    copy_database(source, destination)?;
    let mut db = Connection::open(destination)?;
    restricted_owner::migrate(&mut db)?;
    Ok(())
}

/// Prepare a Linux upgrade directory without opening any service listeners.
#[cfg(target_os = "linux")]
pub fn stage_upgrade(
    source: &Path,
    xray_binary: &Path,
    exported_config: &Path,
    destination: &Path,
) -> Result<(), Box<dyn Error>> {
    stage_upgrade_inner(source, xray_binary, destination, |_| {
        Ok(std::fs::read(exported_config)?)
    })
}

/// Stage a database snapshot and derive its Xray config from that exact snapshot.
#[cfg(target_os = "linux")]
pub fn stage_upgrade_from_sqlite(
    source: &Path,
    xray_binary: &Path,
    destination: &Path,
) -> Result<(), Box<dyn Error>> {
    stage_upgrade_inner(source, xray_binary, destination, |database| {
        let config = crate::runtime_config::from_sqlite(database)?;
        Ok(serde_json::to_vec_pretty(&config)?)
    })
}

#[cfg(target_os = "linux")]
fn stage_upgrade_inner(
    source: &Path,
    xray_binary: &Path,
    destination: &Path,
    render: impl FnOnce(&Path) -> Result<Vec<u8>, Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    use nix::fcntl::{renameat2, RenameFlags};
    use std::fs;

    let parent = destination.parent().filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let candidate = tempfile::Builder::new().prefix(".xui-upgrade-").tempdir_in(parent)?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(candidate.path(), fs::Permissions::from_mode(0o700))?;

    let database = candidate.path().join("x-ui.db");
    stage_sqlite(source, &database)?;
    let raw = render(&database)?;
    let config = serde_json::from_slice(&raw)?;
    crate::xray::check(xray_binary, candidate.path(), "live", config)?;
    let buffer = NamedTempFile::new_in(candidate.path())?;
    use std::io::Write as _;
    buffer.as_file().write_all(&raw)?;
    buffer.as_file().sync_all()?;
    buffer.persist_noclobber(candidate.path().join("xray-source.json"))?;
    fs::File::open(candidate.path())?.sync_all()?;

    renameat2(None, candidate.path(), None, destination, RenameFlags::RENAME_NOREPLACE)
        .map_err(|error| io::Error::from_raw_os_error(error as i32))?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_committed_wal_data_and_keeps_source_and_destination_safe() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("legacy.db");
        let target = directory.path().join("candidate.db");
        let legacy = Connection::open(&source).unwrap();
        legacy.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE settings (id INTEGER, key TEXT, value TEXT);
             CREATE TABLE users (id INTEGER);
             CREATE TABLE clients (id INTEGER, sub_id TEXT);
             CREATE TABLE inbounds (id INTEGER, tag TEXT);
             CREATE TABLE client_inbounds (client_id INTEGER, inbound_id INTEGER);
             CREATE TABLE delegated_admins (id INTEGER, quota_bytes INTEGER);
             CREATE TABLE delegated_groups (id INTEGER);
             CREATE TABLE delegated_clients (id INTEGER);
             INSERT INTO clients VALUES (41, 'existing-subscription');
             INSERT INTO inbounds VALUES (9, 'existing-inbound');
             INSERT INTO client_inbounds VALUES (41, 9);
             INSERT INTO delegated_admins VALUES (2, 200000000000);
             INSERT INTO settings VALUES (1, 'xrayTemplateConfig',
                 '{\"outbounds\":[{\"tag\":\"aether\"}],\"routing\":{\"rules\":[{}]}}');",
        ).unwrap();

        stage_sqlite(&source, &target).unwrap();
        assert!(preflight::compare_sqlite(&source, &target).unwrap().is_empty());
        assert_eq!(preflight::inspect_sqlite(&target).unwrap().stored_outbounds, Some(1));
        let staged = Connection::open(&target).unwrap();
        let has_owner_table = |db: &Connection| db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name = 'rust_restricted_owners'",
            [],
            |row| row.get::<_, i64>(0),
        ).unwrap();
        assert_eq!(has_owner_table(&legacy), 0);
        assert_eq!(has_owner_table(&staged), 1);

        let previous_bytes = std::fs::read(&target).unwrap();
        assert!(stage_sqlite(&source, &source).is_err());
        assert!(stage_sqlite(&source, &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), previous_bytes);
    }

    #[test]
    fn does_not_publish_an_incompatible_source() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("legacy.db");
        let target = directory.path().join("candidate.db");
        Connection::open(&source).unwrap();
        assert!(stage_sqlite(&source, &target).is_err());
        assert!(!target.exists());
    }
}
