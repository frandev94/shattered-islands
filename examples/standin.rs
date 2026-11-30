//! Stand-in for `shattered-islands-gui.exe` in process tests: records its PID in the file named by
//! `SI_STANDIN_PID_FILE`, then sleeps 15 s so a test can tell whether its starter let go of its
//! stdio pipes. It opens no window and never touches the resident.

fn main() {
    if let Some(file) = std::env::var_os("SI_STANDIN_PID_FILE") {
        std::fs::write(file, std::process::id().to_string()).expect("write the PID file");
    }
    std::thread::sleep(std::time::Duration::from_secs(15));
}
