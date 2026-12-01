use std::{env, path::Path, process::ExitCode};

use xui_rust_panel::preflight::inspect_sqlite;

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [command, database] = args.as_slice() else {
        eprintln!("Usage: xui-rust-panel inspect-sqlite <database-copy>");
        return ExitCode::from(2);
    };
    if command != "inspect-sqlite" {
        eprintln!("Usage: xui-rust-panel inspect-sqlite <database-copy>");
        return ExitCode::from(2);
    }
    match inspect_sqlite(Path::new(database)) {
        Ok(inventory) => {
            println!("{inventory:#?}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("Cannot inspect the database: {error}");
            ExitCode::FAILURE
        }
    }
}
