use std::{env, fs, path::Path, process::ExitCode};

use xui_rust_panel::{preflight::{compare_sqlite, inspect_sqlite}, xray};

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let result: Result<(), Box<dyn std::error::Error>> = match args.as_slice() {
        [command, database] if command == "inspect-sqlite" => {
            inspect_sqlite(Path::new(database)).map(|inventory| println!("{inventory:#?}"))
        }
        [command, binary, config] if command == "check-xray" => check_xray(binary.as_ref(), config.as_ref()),
        [command, before, after] if command == "compare-sqlite" => compare_databases(before.as_ref(), after.as_ref()),
        _ => {
            eprintln!("Usage: xui-rust-panel inspect-sqlite <database-copy>");
            eprintln!("       xui-rust-panel check-xray <xray-binary> <config-copy>");
            eprintln!("       xui-rust-panel compare-sqlite <before-copy> <after-copy>");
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
