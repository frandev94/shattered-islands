#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // `args_os`: `args` panics on a non-Unicode argument; the CLI rejects those as usage errors.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let code = match args.first().map(|a| a.to_str()) {
        None => {
            shattered_islands::migrate::startup();
            match shattered_islands::tray::run() {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("fatal: {e:#}");
                    1
                }
            }
        }
        Some(Some("gui")) => {
            shattered_islands::migrate::startup();
            match shattered_islands::gui::run() {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("fatal: {e:#}");
                    1
                }
            }
        }
        Some(Some("mcp")) => match shattered_islands::mcp::run() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("fatal: {e:#}");
                1
            }
        },
        Some(_) => shattered_islands::cli::run(args),
    };
    std::process::exit(code);
}
