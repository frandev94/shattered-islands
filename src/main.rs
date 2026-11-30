// Console exe: the CLI and `mcp`; no arguments or `gui` start `shattered-islands-gui.exe`.

fn main() {
    // `args_os`: `args` panics on a non-Unicode argument; the CLI rejects those as usage errors.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    std::process::exit(shattered_islands::dispatch(
        args,
        shattered_islands::Launch::SpawnGui,
    ));
}
