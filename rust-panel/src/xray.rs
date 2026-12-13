use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    net::{Ipv4Addr, TcpListener},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;
use tempfile::Builder;

use crate::aether::{self, Bridge, RunningBridge};

const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Render and validate a configuration without replacing the live Xray file.
pub fn check(
    binary: &Path,
    config_directory: &Path,
    namespace: &str,
    mut config: Value,
) -> io::Result<()> {
    let binary = binary.canonicalize()?;
    let config_directory = config_directory.canonicalize()?;
    prepare_bridges(&mut config, namespace, |_| true)?;
    validate(&binary, &config_directory, &config, CHECK_TIMEOUT)
}

/// Owns the live Xray child and its Aether sidecars.
pub struct Runtime {
    process: XrayProcess,
    bridges: Vec<(String, RunningBridge)>,
    unavailable_tags: BTreeSet<String>,
    #[cfg(unix)]
    _lock: nix::fcntl::Flock<std::fs::File>,
}

impl Runtime {
    /// Starts a staged runtime using a full rendered Xray configuration and a private work directory.
    pub fn start(
        binary: &Path,
        aether_binary: &Path,
        aether_state_directory: &Path,
        work_directory: &Path,
        namespace: &str,
        mut config: Value,
        bridge_timeout: Duration,
        accounting: Option<&Path>,
    ) -> io::Result<Self> {
        let binary = binary.canonicalize()?;
        let work_directory = work_directory.canonicalize()?;
        #[cfg(unix)]
        let _lock = lock_runtime_directory(&work_directory)?;
        let bridges = prepare_bridges(&mut config, namespace, |port| {
            TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
        })?;

        validate(&binary, &work_directory, &config, CHECK_TIMEOUT)?;
        let mut running = Vec::new();
        let mut unavailable_tags = BTreeSet::new();
        for bridge in bridges {
            let timeout = bridge.startup_timeout(bridge_timeout);
            match bridge.start(aether_binary, aether_state_directory, timeout) {
                Ok(process) => running.push((bridge.tag, process)),
                Err(_) => {
                    unavailable_tags.insert(bridge.tag);
                }
            }
        }
        if !unavailable_tags.is_empty() {
            aether::block_unavailable(outbounds(&mut config)?, &unavailable_tags);
            validate(&binary, &work_directory, &config, CHECK_TIMEOUT)?;
        }

        let config_path = work_directory.join("config.json");
        write_atomic(&config_path, &config)?;
        let mut process = command(&binary, &work_directory);
        process.arg("-c").arg(config_path);
        if let Some(database) = accounting {
            process.arg("--managed-db").arg(database);
        }
        let child = process.spawn()?;
        let mut process = XrayProcess(child);
        if wait_for_exit(&mut process.0, Duration::from_millis(250))?.is_some() {
            return Err(io::Error::other("Xray exited at startup"));
        }
        Ok(Self {
            process,
            bridges: running,
            unavailable_tags,
            #[cfg(unix)]
            _lock,
        })
    }

    pub fn unavailable_tags(&self) -> &BTreeSet<String> {
        &self.unavailable_tags
    }

    /// Detect a child failure and let the supervisor restart the whole generation.
    pub fn check_health(&mut self) -> io::Result<()> {
        if !self.is_running()? {
            return Err(io::Error::other("Xray stopped"));
        }
        let failed = self.failed_bridges()?;
        if failed.len() > self.unavailable_tags.len() {
            return Err(io::Error::other("An active Aether sidecar stopped"));
        }
        Ok(())
    }

    pub fn is_running(&mut self) -> io::Result<bool> {
        Ok(self.process.0.try_wait()?.is_none())
    }

    pub fn failed_bridges(&mut self) -> io::Result<BTreeSet<String>> {
        let mut failed = self.unavailable_tags.clone();
        for (tag, process) in &mut self.bridges {
            if !process.is_running()? {
                failed.insert(tag.clone());
            }
        }
        Ok(failed)
    }
}

#[cfg(unix)]
fn lock_runtime_directory(directory: &Path) -> io::Result<nix::fcntl::Flock<std::fs::File>> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if directory.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(invalid("Xray runtime directory must be private (mode 0700)"));
    }
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true)
        .mode(0o600).custom_flags(nix::libc::O_NOFOLLOW).open(directory.join(".runtime.lock"))?;
    nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock)
        .map_err(|(_, error)| io::Error::from_raw_os_error(error as i32))
}

fn prepare_bridges(
    config: &mut Value,
    namespace: &str,
    available: impl Fn(u16) -> bool,
) -> io::Result<Vec<Bridge>> {
    let root = config.as_object_mut().ok_or_else(|| invalid("Expected an Xray config object"))?;
    if root.get("outbounds").is_none_or(Value::is_null) {
        return Ok(Vec::new());
    }
    let reserved = root.get("inbounds").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|inbound| inbound.get("port").and_then(Value::as_u64))
        .filter_map(|port| u16::try_from(port).ok())
        .collect();
    aether::render(outbounds(config)?, namespace, &BTreeMap::new(), &reserved, available)
}

fn outbounds(config: &mut Value) -> io::Result<&mut Vec<Value>> {
    config.get_mut("outbounds").and_then(Value::as_array_mut)
        .ok_or_else(|| invalid("Expected Xray outbounds to be an array"))
}

fn validate(binary: &Path, work_directory: &Path, config: &Value, timeout: Duration) -> io::Result<()> {
    let mut checked = config.clone();
    if let Some(outbounds) = checked.get_mut("outbounds").and_then(Value::as_array_mut) {
        for outbound in outbounds {
            if outbound["protocol"].as_str().is_some_and(|p| p.eq_ignore_ascii_case("wireguard")) {
                if let Some(settings) = outbound.get_mut("settings").and_then(Value::as_object_mut) {
                    settings.insert("noKernelTun".into(), Value::Bool(true));
                }
            }
        }
    }
    let mut test_config = Builder::new().prefix(".config-check-").suffix(".json")
        .tempfile_in(work_directory)?;
    serde_json::to_writer(test_config.as_file_mut(), &checked).map_err(io::Error::other)?;
    test_config.as_file_mut().flush()?;
    let mut child = XrayProcess(command(binary, work_directory)
        .args(["run", "-test", "-c"])
        .arg(test_config.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?);
    match wait_for_exit(&mut child.0, timeout)? {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(io::Error::other(format!("Xray rejected the configuration ({status})"))),
        None => {
            child.0.kill()?;
            child.0.wait()?;
            Err(io::Error::new(io::ErrorKind::TimedOut, "Xray configuration check timed out"))
        }
    }
}

fn command(binary: &Path, work_directory: &Path) -> Command {
    let mut command = Command::new(binary);
    command.current_dir(work_directory).stdin(Stdio::null());
    if std::env::var_os("XRAY_LOCATION_ASSET").is_none()
        && std::env::var_os("xray.location.asset").is_none()
    {
        if let Some(directory) = binary.parent() {
            command.env("XRAY_LOCATION_ASSET", directory);
        }
    }
    command
}

fn write_atomic(path: &Path, config: &Value) -> io::Result<()> {
    let directory = path.parent().ok_or_else(|| invalid("Missing config directory"))?;
    let mut temporary = Builder::new().prefix(".config-").tempfile_in(directory)?;
    serde_json::to_writer_pretty(temporary.as_file_mut(), config).map_err(io::Error::other)?;
    temporary.as_file_mut().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    std::fs::File::open(directory)?.sync_all()?;
    Ok(())
}

struct XrayProcess(Child);

impl Drop for XrayProcess {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(None)) {
            return;
        }
        #[cfg(unix)]
        if nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(self.0.id() as i32),
            nix::sys::signal::Signal::SIGTERM,
        ).is_ok() && matches!(wait_for_exit(&mut self.0, STOP_TIMEOUT), Ok(Some(_))) {
            return;
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let started = Instant::now();
    loop {
        let status = child.try_wait()?;
        if status.is_some() || started.elapsed() >= timeout {
            return Ok(status);
        }
        thread::sleep(POLL_INTERVAL.min(timeout.saturating_sub(started.elapsed())));
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use serde_json::json;

    use super::*;

    fn fake_xray(directory: &Path) -> std::path::PathBuf {
        let binary = directory.join("fake-xray");
        fs::write(&binary, r#"#!/bin/sh
set -eu
if [ "$1" = run ]; then
    test "$2" = -test
    test "$3" = -c
    cp "$4" checked.json
    if grep -q rejected "$4"; then exit 13; fi
    exit 0
fi
test "$1" = -c
test -r "$2"
trap 'exit 0' TERM INT
while :; do sleep 0.1; done
"#).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        binary
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn validates_without_overwriting_live_config_or_opening_kernel_wireguard() {
        let dir = tempfile::tempdir().unwrap();
        let binary = fake_xray(dir.path());
        let live_config = dir.path().join("config.json");
        fs::write(&live_config, b"existing").unwrap();
        let config = json!({
            "outbounds":[{"protocol":"wireguard","settings":{"noKernelTun":false}}]
        });
        check(&binary, dir.path(), "live", config.clone()).unwrap();
        assert_eq!(fs::read(&live_config).unwrap(), b"existing");
        let checked = read_json(&dir.path().join("checked.json"));
        assert_eq!(checked["outbounds"][0]["settings"]["noKernelTun"], true);
        assert_eq!(config["outbounds"][0]["settings"]["noKernelTun"], false);
        assert!(check(&binary, dir.path(), "live", json!({"marker":"rejected"})).is_err());
        assert_eq!(fs::read(&live_config).unwrap(), b"existing");
        assert!(!fs::read_dir(dir.path()).unwrap().any(|entry| {
            entry.unwrap().file_name().to_string_lossy().starts_with(".config-check-")
        }));
    }

    #[test]
    fn unavailable_masque_psiphon_uses_same_tag_and_blocks_the_route() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let binary = fake_xray(dir.path());
        let routing = json!({"rules":[{"type":"field","inboundTag":["in-1"],"outboundTag":"masque-psiphon"}]});
        let mut runtime = Runtime::start(
            &binary,
            &dir.path().join("missing-aether"),
            &dir.path().join("aether-state"),
            dir.path(),
            "live",
            json!({
                "routing": routing,
                "outbounds": [
                    {"protocol":"freedom","tag":"direct"},
                    {"protocol":"aether","tag":"masque-psiphon",
                     "settings":{"uri":"aether://162.159.199.111:1701?protocol=masque&psiphon=chain"}}
                ]
            }),
            Duration::from_secs(1), None,
        ).unwrap();
        assert!(runtime.is_running().unwrap());
        runtime.check_health().unwrap();
        assert_eq!(lock_runtime_directory(dir.path()).err().unwrap().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(runtime.failed_bridges().unwrap(), BTreeSet::from(["masque-psiphon".to_owned()]));
        let config_path = dir.path().join("config.json");
        let config = read_json(&config_path);
        assert_eq!(config["routing"], routing);
        assert_eq!(config["outbounds"][1], json!({"protocol":"blackhole","tag":"masque-psiphon"}));
        assert_eq!(fs::metadata(config_path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
