#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// GUI exe: the resident (tray) and the panel run in this process.

fn main() {
    // `args_os`: `args` panics on a non-Unicode argument; the CLI rejects those as usage errors.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    std::process::exit(shattered_islands::dispatch(
        args,
        shattered_islands::Launch::InProcess,
    ));
}
