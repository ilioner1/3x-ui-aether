use std::{env, fs, path::Path, process::ExitCode};

use xui_rust_panel::{migration, preflight::{compare_sqlite, inspect_sqlite}, preview, runtime_config, subscriptions, xray};

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let result: Result<(), Box<dyn std::error::Error>> = match args.as_slice() {
        [command, database, binary] if command == "check-xray-from-sqlite" => {
            check_xray_from_sqlite(Path::new(database), Path::new(binary))
        }
        [command, database] if command == "inspect-sqlite" => {
            inspect_sqlite(Path::new(database)).map(|inventory| println!("{inventory:#?}"))
        }
        [command, binary, config] if command == "check-xray" => check_xray(binary.as_ref(), config.as_ref()),
        #[cfg(unix)]
        [command, xray, aether, state, work, config] if command == "run-xray" => {
            run_xray(xray.as_ref(), aether.as_ref(), state.as_ref(), work.as_ref(), config.as_ref())
        }
        #[cfg(unix)]
        [command, xray, aether, state, work, database] if command == "run-xray-from-sqlite" => {
            runtime_config::from_sqlite(Path::new(database)).and_then(|config|
                supervise_xray(xray.as_ref(), aether.as_ref(), state.as_ref(), work.as_ref(), config, Some(Path::new(database).to_path_buf()), None))
        }
        #[cfg(unix)]
        [command, database, dist, host, panel_port, subscription_port, xray, aether, state, work]
            if command == "serve-integrated" || command == "serve-native" => (|| {
                let database = Path::new(database);
                let native = command == "serve-native";
                let changes = std::sync::Arc::new(tokio::sync::Notify::new());
                let panel = if native {
                    preview::managed(database, Path::new(dist), Path::new(xray), changes.clone())?
                } else {
                    preview::router(database, Path::new(dist))?
                };
                let subscriptions = subscriptions::preview(database, &host.to_string_lossy())?;
                let parse_port = |value: &std::ffi::OsStr| value.to_string_lossy().parse::<std::num::NonZeroU16>();
                let http = HttpServices {
                    native, changes, panel,
                    subscriptions,
                    panel_port: parse_port(panel_port)?.get(),
                    subscription_port: parse_port(subscription_port)?.get(),
                };
                supervise_xray(
                    xray.as_ref(), aether.as_ref(), state.as_ref(), work.as_ref(),
                    if native {runtime_config::for_metered_runtime(database)?} else {runtime_config::from_sqlite(database)?}, Some(database.to_path_buf()), Some(http),
                )
            })(),
        #[cfg(target_os = "linux")]
        [command, database, xray, config, destination] if command == "stage-upgrade" => {
            migration::stage_upgrade(
                Path::new(database), Path::new(xray), Path::new(config), Path::new(destination),
            ).map(|()| println!("Verified upgrade candidate directory saved."))
        }
        #[cfg(target_os = "linux")]
        [command, database, xray, destination] if command == "stage-upgrade-from-sqlite" => {
            migration::stage_upgrade_from_sqlite(
                Path::new(database), Path::new(xray), Path::new(destination),
            ).map(|()| println!("Verified database and generated Xray configuration saved."))
        }
        [command, staged_database, slug, username] if command == "create-restricted-owner" => {
            create_restricted_owner(Path::new(staged_database), slug, username)
        }
        [command, source, destination] if command == "stage-sqlite" => {
            migration::stage_sqlite(Path::new(source), Path::new(destination))
                .map(|()| println!("Verified SQLite upgrade candidate saved."))
        }
        [command, before, after] if command == "compare-sqlite" => compare_databases(before.as_ref(), after.as_ref()),
        [command, database, host] if command == "serve-subscriptions-preview" => {
            serve_preview(subscriptions::preview(Path::new(database), &host.to_string_lossy()))
        }
        [command, database, dist] if command == "serve-preview" => {
            serve_preview(preview::router(database.as_ref(), dist.as_ref()))
        }
        [command, database, dist, port] if command == "serve-preview-on-loopback" => {
            port.to_string_lossy().parse::<std::num::NonZeroU16>()
                .map_err(|error| error.into())
                .and_then(|port| serve_on_loopback(preview::router(database.as_ref(), dist.as_ref()), port.get()))
        }
        [command, database, dist] if command == "serve-migration-preview" => {
            serve_migration_preview(database.as_ref(), dist.as_ref(), None)
        }
        [command, database, dist, xray] if command == "serve-migration-preview" => {
            serve_migration_preview(database.as_ref(), dist.as_ref(), Some(xray.as_ref()))
        }
        _ => {
            eprintln!("Usage: xui-rust-panel inspect-sqlite <database-copy>");
            eprintln!("       xui-rust-panel check-xray <xray-binary> <config-copy>");
            eprintln!("       xui-rust-panel check-xray-from-sqlite <database-copy> <xray-binary>");
            #[cfg(unix)]
            eprintln!("       xui-rust-panel run-xray <xray> <aether> <aether-state> <private-runtime-dir> <exported-config>");
            #[cfg(unix)]
            eprintln!("       xui-rust-panel run-xray-from-sqlite <xray> <aether> <aether-state> <private-runtime-dir> <database>");
            #[cfg(unix)]
            eprintln!("       xui-rust-panel serve-native <staged-db> <built-ui> <share-host> <panel-port> <subscription-port> <xui-core> <aether> <aether-state> <runtime-dir>");
            eprintln!("       xui-rust-panel serve-integrated <database-copy> <built-ui> <share-host> <panel-port> <subscription-port> <xray> <aether> <aether-state> <runtime-dir>");
            #[cfg(target_os = "linux")]
            eprintln!("       xui-rust-panel stage-upgrade <database> <xray> <exported-config> <new-directory>");
            #[cfg(target_os = "linux")]
            eprintln!("       xui-rust-panel stage-upgrade-from-sqlite <database> <xray> <new-directory>");
            eprintln!("       xui-rust-panel stage-sqlite <source-database> <new-candidate>");
            eprintln!("       xui-rust-panel create-restricted-owner <staged-database> <login-slug> <username>");
            eprintln!("       xui-rust-panel compare-sqlite <before-copy> <after-copy>");
            eprintln!("       xui-rust-panel serve-subscriptions-preview <database-copy> <share-host>");
            eprintln!("       xui-rust-panel serve-preview <database-copy> <built-ui>");
            eprintln!("       xui-rust-panel serve-preview-on-loopback <database-copy> <built-ui> <port>");
            eprintln!("       xui-rust-panel serve-migration-preview <database> <built-ui> [xray-binary]");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn create_restricted_owner(
    database: &Path,
    slug: &std::ffi::OsStr,
    username: &std::ffi::OsStr,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::{io, time::Duration};
    use xui_rust_panel::{permissions::Role, restricted_owner::{self, AccountChange}};

    let slug = slug.to_str().ok_or("Login slug must be UTF-8")?;
    let username = username.to_str().ok_or("Username must be UTF-8")?;
    let mut db = rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_secs(2))?;

    // The account table is created during staging. Never initialize it in the source DB here.
    let mut secret = [0; 24];
    getrandom::fill(&mut secret).map_err(|error| io::Error::other(error.to_string()))?;
    let password = data_encoding::BASE64URL_NOPAD.encode(&secret);
    let account_id = restricted_owner::save(&mut db, Role::Owner, None, AccountChange {
        login_slug: slug,
        username,
        password: Some(&password),
    })?;
    println!("{}", serde_json::json!({
        "id": account_id, "loginSlug": slug, "username": username, "password": password
    }));
    Ok(())
}

fn serve_migration_preview(database: &Path, dist: &Path, xray: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
    let staging = preview::MigrationPreview::from_database_with_xray(database, dist, xray)?;
    serve_preview(Ok(staging.app.clone()))
}

fn serve_preview(app: Result<axum::Router, Box<dyn std::error::Error>>) -> Result<(), Box<dyn std::error::Error>> {
    serve_on_loopback(app, 0)
}

fn serve_on_loopback(app: Result<axum::Router, Box<dyn std::error::Error>>, port: u16) -> Result<(), Box<dyn std::error::Error>> {
    let app = app?;
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
        println!("Local panel preview listening on http://{}", listener.local_addr()?);
        axum::serve(listener, app).await?;
        Ok(())
    })
}

fn compare_databases(before: &Path, after: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let differences = compare_sqlite(before, after)?;
    if differences.is_empty() {
        println!("All legacy SQLite table values match.");
        Ok(())
    } else {
        for difference in differences {
            eprintln!("{difference:?}");
        }
        Err("Staged upgrade changed legacy SQLite data.".into())
    }
}

fn check_xray(binary: &Path, config: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let value = serde_json::from_reader(fs::File::open(config)?)?;
    let scratch = tempfile::tempdir()?;
    xray::check(binary, scratch.path(), "live", value)?;
    println!("Xray accepted the staged configuration.");
    Ok(())
}

#[cfg(unix)]
fn run_xray(
    xray_binary: &Path, aether_binary: &Path, aether_state: &Path,
    runtime_dir: &Path, input: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let input = input.canonicalize()?;
    if runtime_dir.canonicalize()?.join("config.json") == input {
        return Err("The input configuration must be outside the generated runtime config path".into());
    }
    let config = serde_json::from_reader(fs::File::open(input)?)?;
    supervise_xray(xray_binary, aether_binary, aether_state, runtime_dir, config, None, None)
}

#[cfg(unix)]
struct HttpServices {
    native: bool,
    changes: std::sync::Arc<tokio::sync::Notify>,
    panel: axum::Router,
    subscriptions: axum::Router,
    panel_port: u16,
    subscription_port: u16,
}

#[cfg(unix)]
impl HttpServices {
    async fn serve(self) -> std::io::Result<()> {
        use std::net::Ipv4Addr;
        let panel = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, self.panel_port)).await?;
        let subscriptions = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, self.subscription_port)).await?;
        println!("Rust panel listening on http://{}", panel.local_addr()?);
        println!("Rust subscriptions listening on http://{}", subscriptions.local_addr()?);
        tokio::try_join!(
            async { axum::serve(panel, self.panel).await },
            async { axum::serve(subscriptions, self.subscriptions).await },
        )?;
        Ok(())
    }
}

#[cfg(unix)]
fn supervise_xray(
    xray_binary: &Path,
    aether_binary: &Path,
    aether_state: &Path,
    runtime_dir: &Path,
    config: serde_json::Value,
    database: Option<std::path::PathBuf>,
    http: Option<HttpServices>,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::{os::unix::fs::OpenOptionsExt, time::Duration};
    use tokio::signal::unix::{signal, SignalKind};

    let xray_binary = xray_binary.to_path_buf();
    let aether_binary = aether_binary.to_path_buf();
    let aether_state = aether_state.to_path_buf();
    let runtime_dir = runtime_dir.canonicalize()?;
    let lock_file = std::fs::OpenOptions::new().create(true).truncate(false).write(true)
        .mode(0o600).custom_flags(nix::libc::O_NOFOLLOW).open(runtime_dir.join(".supervisor.lock"))?;
    let _supervisor = nix::fcntl::Flock::lock(lock_file, nix::fcntl::FlockArg::LockExclusiveNonblock)
        .map_err(|(_, error)| std::io::Error::from_raw_os_error(error as i32))?;
    let database = database.map(|path| path.canonicalize()).transpose()?;
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let mut term = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut hangup = signal(SignalKind::hangup())?;
        let xray_binary_for_reload = xray_binary.clone();
        let changes = http.as_ref().map(|h| h.changes.clone()).unwrap_or_default();
        let accounting = if http.as_ref().is_some_and(|h| h.native) { database.clone() } else { None };
        let metered = accounting.is_some();
        let start = move |config| xray::Runtime::start(
            &xray_binary, &aether_binary, &aether_state, &runtime_dir,
            "live", config, Duration::from_secs(30), accounting.as_deref(),
        );
        let initial = config.clone();
        let launch = start.clone();
        let mut startup = tokio::task::spawn_blocking(move || launch(initial));

        let mut runtime = tokio::select! {
            result = &mut startup => result??,
            _ = term.recv() => { drop(startup.await?); return Ok(()); },
            _ = interrupt.recv() => { drop(startup.await?); return Ok(()); },
        };
        if http.is_some() && !runtime.unavailable_tags().is_empty() {
            return Err("Integrated startup failed because an Aether route could not start".into());
        }
        println!("Xray started with {} blocked Aether route(s)", runtime.unavailable_tags().len());
        let listeners = http.map(|services| tokio::spawn(services.serve()));
        let http = async {
            match listeners {
                Some(task) => task.await.map_err(std::io::Error::other)?,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(http);
        let mut current = config;
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = term.recv() => return Ok(()),
                _ = interrupt.recv() => return Ok(()),
                result = &mut http => return Ok(result?),
                _ = interval.tick() => runtime.check_health()?,
                _ = async {
                    tokio::select! {
                        _ = hangup.recv() => (),
                        _ = changes.notified() => (),
                    }
                } => {
                    let Some(database) = database.clone() else { continue; };
                    let candidate = tokio::task::spawn_blocking(move || {
                        (if metered {runtime_config::for_metered_runtime(&database)} else {runtime_config::from_sqlite(&database)}).map_err(|_| ())
                    }).await?;
                    let Ok(candidate) = candidate else {
                        eprintln!("Reload rejected while reading SQLite; previous configuration retained");
                        continue;
                    };
                    if candidate == current {
                        continue;
                    }
                    let checker = xray_binary_for_reload.clone();
                    let copy = candidate.clone();
                    if tokio::task::spawn_blocking(move || {
                        let scratch = tempfile::tempdir()?;
                        xray::check(&checker, scratch.path(), "live", copy)
                    }).await?.is_err() {
                        eprintln!("Reload rejected by Xray validation; previous configuration retained");
                        continue;
                    }
                    let previous_unavailable = runtime.unavailable_tags().clone();
                    let launch = start.clone();
                    let backup = current.clone();
                    let chosen = candidate.clone();
                    let (next, applied) = tokio::task::spawn_blocking(move || {
                        drop(runtime);
                        if let Ok(next) = launch(chosen) {
                            if next.unavailable_tags().is_subset(&previous_unavailable) {
                                return Ok((next, true));
                            }
                            drop(next);
                        }
                        let restored = launch(backup)?;
                        if !restored.unavailable_tags().is_subset(&previous_unavailable) {
                            return Err(std::io::Error::other("Xray rollback failed to restore the previous routes"));
                        }
                        Ok((restored, false))
                    }).await??;
                    runtime = next;
                    if applied {
                        current = candidate;
                        println!("Reload applied from SQLite");
                    } else {
                        eprintln!("Reload failed while starting Xray; previous configuration restored");
                    }
                },
            }
        }
    })
}

fn check_xray_from_sqlite(database: &Path, binary: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let value = runtime_config::for_metered_runtime(database)?;
    let scratch = tempfile::tempdir()?;
    xray::check(binary, scratch.path(), "live", value)?;
    println!("Xray accepted the configuration rendered from SQLite.");
    Ok(())
}
