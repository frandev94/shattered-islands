//! Shattered Islands engine: window state, islands, re-assert guard, profiles, IPC and the
//! resident engine that owns every managed window. `main.rs` (the console exe) and
//! `bin/shattered-islands-gui.rs` (the GUI exe) both call [`dispatch`].

pub mod autostart;
pub mod cli;
pub mod diagnose;
pub mod engine;
pub mod guard;
pub mod gui;
pub mod i18n;
#[warn(missing_docs)]
pub mod ipc;
#[warn(missing_docs)]
pub mod islands;
pub mod mcp;
pub mod migrate;
#[warn(missing_docs)]
pub mod profiles;
pub mod settings;
pub mod state_store;
pub mod tray;
pub mod watcher;
pub mod win32;
#[warn(missing_docs)]
pub mod window_state;

/// Pre-rename id of the pipe, the mutexes and the data folders. Compat: used only to detect and copy
/// from an older version; kept for 3 releases after v0.3.0.
pub(crate) const LEGACY_ID: &str = "BorderlessShatter";

/// `os error N` for an OS error, else the error's own (English, non-OS) text: messages stay
/// English-only whatever the OS language.
pub(crate) fn io_text(e: &std::io::Error) -> String {
    e.raw_os_error()
        .map_or_else(|| e.to_string(), |n| format!("os error {n}"))
}

/// Replaces `path` with `bytes` through `<path>.tmp`, synced to disk before the rename, so a
/// reader or a power cut sees the old file or the new one, never a torn or empty one.
pub(crate) fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    replace_via_tmp(path, bytes, true)
}

/// Replaces `path` with `bytes` through `<path>.tmp` and a rename, **without** flushing to disk:
/// any reader sees the old file or the new one, and it survives the process dying, but a power
/// cut can leave it torn. Only for files whose content means nothing after a reboot.
pub(crate) fn replace_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    replace_via_tmp(path, bytes, false)
}

fn replace_via_tmp(path: &std::path::Path, bytes: &[u8], sync: bool) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let write = || {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        if sync {
            f.sync_all()?;
        }
        drop(f); // closed before the rename: Windows refuses to move an open file
        std::fs::rename(&tmp, path)
    };
    let r = write();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// Env var `new`, else the pre-rename `old` (one stderr warning per process and name).
/// Compat: the BORDERLESS_SHATTER_* names are kept for 3 releases after v0.3.0.
pub(crate) fn env_var(
    new: &str,
    old: &str,
    warned: &std::sync::Once,
) -> Option<std::ffi::OsString> {
    env_var_in(
        new,
        old,
        warned,
        |k| std::env::var_os(k),
        |m| eprintln!("{m}"),
    )
}

/// [`env_var`] over an injected variable lookup and warning sink (the real ones read the process
/// environment and write stderr).
fn env_var_in(
    new: &str,
    old: &str,
    warned: &std::sync::Once,
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
    warn: impl FnOnce(String),
) -> Option<std::ffi::OsString> {
    let (v, deprecated) = pick_env(lookup(new), lookup(old));
    if deprecated {
        warned.call_once(|| warn(format!("warning: {old} is deprecated; use {new}")));
    }
    v
}

fn pick_env(
    new: Option<std::ffi::OsString>,
    old: Option<std::ffi::OsString>,
) -> (Option<std::ffi::OsString>, bool) {
    match (new, old) {
        (Some(n), _) => (Some(n), false),
        (None, Some(o)) => (Some(o), true),
        (None, None) => (None, false),
    }
}

/// Which exe is calling [`dispatch`].
#[derive(Clone, Copy, Debug)]
pub enum Launch {
    /// The GUI exe: runs the resident and the panel in its own process.
    InProcess,
    /// The console exe: starts the GUI exe beside it for the resident and the panel.
    SpawnGui,
}

/// File name of the GUI exe, which sits beside the console exe.
const GUI_EXE: &str = "shattered-islands-gui.exe";

/// What [`dispatch`] does for a first argument and a [`Launch`] mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Mcp,
    /// Start the GUI exe with these arguments (none: the resident; `gui`: the panel).
    SpawnGui(&'static [&'static str]),
    Tray,
    Panel,
    Cli,
}

/// `first` is the first argument as `to_str` gives it (`Some(None)`: not Unicode).
fn route(first: Option<Option<&str>>, mode: Launch) -> Route {
    match (first, mode) {
        (Some(Some("mcp")), _) => Route::Mcp,
        (None, Launch::SpawnGui) => Route::SpawnGui(&[]),
        (Some(Some("gui")), Launch::SpawnGui) => Route::SpawnGui(&["gui"]),
        (None, Launch::InProcess) => Route::Tray,
        (Some(Some("gui")), Launch::InProcess) => Route::Panel,
        _ => Route::Cli,
    }
}

/// `shattered-islands[-gui] <subcommand> …` (program name already stripped). Returns the exit
/// code: `mcp` runs here, no arguments or `gui` start the resident or the panel (in this process
/// or, from the console exe, in the GUI exe), anything else is the CLI.
pub fn dispatch(args: Vec<std::ffi::OsString>, mode: Launch) -> i32 {
    let result = match route(args.first().map(|a| a.to_str()), mode) {
        Route::Mcp => mcp::run(),
        Route::SpawnGui(gui_args) => return spawn_gui(gui_args),
        Route::Tray => {
            migrate::startup();
            tray::run()
        }
        Route::Panel => {
            migrate::startup();
            gui::run()
        }
        Route::Cli => return cli::run(args),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("fatal: {e:#}");
            1
        }
    }
}

/// The GUI exe: this exe if it is the GUI exe, else the one beside it.
pub fn gui_exe() -> std::io::Result<std::path::PathBuf> {
    std::env::current_exe().map(|exe| gui_exe_for(&exe))
}

fn gui_exe_for(exe: &std::path::Path) -> std::path::PathBuf {
    if exe
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case(GUI_EXE))
    {
        exe.to_path_buf()
    } else {
        exe.with_file_name(GUI_EXE)
    }
}

/// Starts the GUI exe detached (exit code 0), or writes why not to stderr (exit code 1).
fn spawn_gui(args: &[&str]) -> i32 {
    exit_code(spawn_gui_with(gui_exe(), args, gui::spawn_detached))
}

/// 0 for `Ok`; for `Err(msg)` writes `fatal: <msg>` to stderr and gives 1.
fn exit_code(started: Result<(), String>) -> i32 {
    match started {
        Ok(()) => 0,
        Err(msg) => {
            eprintln!("fatal: {msg}");
            1
        }
    }
}

/// [`spawn_gui`] over an injected exe lookup and starter; `Err` is the text after `fatal: `.
fn spawn_gui_with(
    exe: std::io::Result<std::path::PathBuf>,
    args: &[&str],
    start: impl FnOnce(&[&str]) -> std::io::Result<()>,
) -> Result<(), String> {
    let exe = exe.map_err(|e| io_text(&e))?;
    if !exe.is_file() {
        return Err(format!("{} not found", exe.display()));
    }
    start(args).map_err(|e| io_text(&e))
}

#[cfg(test)]
mod tests {
    use super::{
        GUI_EXE, Launch, Route, exit_code, gui_exe, gui_exe_for, pick_env, route, spawn_gui_with,
    };
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    fn s(v: &str) -> Option<OsString> {
        Some(OsString::from(v))
    }

    #[test]
    fn pick_env_prefers_the_new_name() {
        assert_eq!(pick_env(s("n"), s("o")), (s("n"), false));
        assert_eq!(pick_env(s("n"), None), (s("n"), false));
    }

    #[test]
    fn pick_env_falls_back_to_the_old_name_and_flags_it() {
        assert_eq!(pick_env(None, s("o")), (s("o"), true));
    }

    #[test]
    fn pick_env_with_neither_is_none() {
        assert_eq!(pick_env(None, None), (None, false));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("si-replace-{tag}-{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tmp_of(p: &Path) -> PathBuf {
        let mut t = p.as_os_str().to_owned();
        t.push(".tmp");
        PathBuf::from(t)
    }

    fn replaces_and_leaves_no_temp(write: fn(&Path, &[u8]) -> std::io::Result<()>, tag: &str) {
        let dir = temp_dir(tag);
        let p = dir.join("f.json");
        write(&p, b"one").unwrap();
        write(&p, b"two").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        assert!(!tmp_of(&p).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn removes_the_temp_when_the_rename_fails(
        write: fn(&Path, &[u8]) -> std::io::Result<()>,
        tag: &str,
    ) {
        let dir = temp_dir(tag);
        let p = dir.join("target");
        std::fs::create_dir(&p).unwrap();
        assert!(write(&p, b"x").is_err());
        assert!(!tmp_of(&p).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_file_replaces_and_leaves_no_temp() {
        replaces_and_leaves_no_temp(super::replace_file, "rf");
    }

    #[test]
    fn replace_file_removes_the_temp_when_the_rename_fails() {
        removes_the_temp_when_the_rename_fails(super::replace_file, "rfe");
    }

    #[test]
    fn write_atomic_replaces_and_leaves_no_temp() {
        replaces_and_leaves_no_temp(super::write_atomic, "wa");
    }

    #[test]
    fn write_atomic_removes_the_temp_when_the_rename_fails() {
        removes_the_temp_when_the_rename_fails(super::write_atomic, "wae");
    }

    proptest::proptest! {
        #[test]
        fn pick_env_new_name_wins_whatever_the_old(n in ".*", o in proptest::option::of(".*")) {
            let n = OsString::from(n);
            proptest::prop_assert_eq!(pick_env(Some(n.clone()), o.map(OsString::from)), (Some(n), false));
        }

        #[test]
        fn pick_env_old_name_alone_is_used_and_flagged(o in ".*") {
            let o = OsString::from(o);
            proptest::prop_assert_eq!(pick_env(None, Some(o.clone())), (Some(o), true));
        }
    }

    use super::env_var_in;
    use std::cell::RefCell;
    use std::sync::Once;

    /// Runs `env_var_in("NEW", "OLD", ..)` over `vars`; returns the value and the warnings written.
    fn read(
        vars: &[(&str, &str)],
        warned: &Once,
        warnings: &RefCell<Vec<String>>,
    ) -> Option<OsString> {
        env_var_in(
            "NEW",
            "OLD",
            warned,
            |k| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(*v))
            },
            |m| warnings.borrow_mut().push(m),
        )
    }

    #[test]
    fn env_var_reads_the_new_name_before_the_old_and_stays_silent() {
        let warnings = RefCell::new(Vec::new());
        let both = read(&[("NEW", "n"), ("OLD", "o")], &Once::new(), &warnings);
        assert_eq!(both, s("n"));
        let only_new = read(&[("NEW", "n")], &Once::new(), &warnings);
        assert_eq!(only_new, s("n"));
        let neither = read(&[], &Once::new(), &warnings);
        assert_eq!(neither, None);
        assert!(warnings.borrow().is_empty(), "{:?}", warnings.borrow());
    }

    #[test]
    fn env_var_old_name_alone_warns_once_with_the_exact_text() {
        let (warned, warnings) = (Once::new(), RefCell::new(Vec::new()));
        assert_eq!(read(&[("OLD", "o")], &warned, &warnings), s("o"));
        assert_eq!(read(&[("OLD", "o")], &warned, &warnings), s("o"));
        assert_eq!(
            *warnings.borrow(),
            ["warning: OLD is deprecated; use NEW".to_owned()],
            "one warning per process, however often the variable is read"
        );
    }

    #[test]
    fn no_args_from_the_console_exe_start_the_resident() {
        assert_eq!(route(None, Launch::SpawnGui), Route::SpawnGui(&[]));
    }

    #[test]
    fn gui_from_the_console_exe_forwards_gui_to_the_gui_exe() {
        assert_eq!(
            route(Some(Some("gui")), Launch::SpawnGui),
            Route::SpawnGui(&["gui"])
        );
    }

    #[test]
    fn the_gui_exe_runs_the_resident_and_the_panel_itself() {
        assert_eq!(route(None, Launch::InProcess), Route::Tray);
        assert_eq!(route(Some(Some("gui")), Launch::InProcess), Route::Panel);
    }

    #[test]
    fn mcp_and_the_cli_route_the_same_in_both_modes() {
        for mode in [Launch::SpawnGui, Launch::InProcess] {
            assert_eq!(route(Some(Some("mcp")), mode), Route::Mcp);
            assert_eq!(route(Some(Some("list-islands")), mode), Route::Cli);
            assert_eq!(route(Some(Some("")), mode), Route::Cli);
            assert_eq!(route(Some(None), mode), Route::Cli, "non-Unicode first arg");
        }
    }

    #[test]
    fn gui_exe_is_the_sibling_of_a_console_exe() {
        assert_eq!(
            gui_exe_for(Path::new(r"C:\x\shattered-islands.exe")),
            PathBuf::from(r"C:\x\shattered-islands-gui.exe")
        );
        assert_eq!(
            gui_exe_for(Path::new(r"C:\x\deps\shattered_islands-1a2b.exe")),
            PathBuf::from(r"C:\x\deps\shattered-islands-gui.exe")
        );
    }

    #[test]
    fn the_gui_exe_is_its_own_gui_exe_whatever_the_case() {
        for p in [
            r"C:\x\shattered-islands-gui.exe",
            r"C:\x\Shattered-Islands-GUI.EXE",
        ] {
            assert_eq!(gui_exe_for(Path::new(p)), PathBuf::from(p));
        }
    }

    #[test]
    fn gui_exe_sits_beside_the_running_exe() {
        let me = std::env::current_exe().expect("current exe");
        let gui = gui_exe().expect("gui exe");
        assert_eq!(gui.parent(), me.parent());
        assert_eq!(gui.file_name().and_then(|n| n.to_str()), Some(GUI_EXE));
    }

    proptest::proptest! {
        #[test]
        fn gui_exe_for_always_names_the_gui_exe_in_the_same_folder(
            dir in "[a-zA-Z0-9 _.-]{1,12}",
            name in "[a-zA-Z0-9 _.-]{1,16}",
        ) {
            let exe = PathBuf::from(format!(r"C:\{dir}\{name}.exe"));
            let gui = gui_exe_for(&exe);
            let file = gui.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
            proptest::prop_assert!(file.eq_ignore_ascii_case(GUI_EXE), "{file}");
            proptest::prop_assert_eq!(gui.parent(), exe.parent());
        }
    }

    #[test]
    fn exit_code_is_0_for_a_started_gui_exe_and_1_for_a_failure() {
        assert_eq!(exit_code(Ok(())), 0);
        assert_eq!(exit_code(Err("x not found".to_owned())), 1);
    }

    #[test]
    fn spawn_gui_with_starts_an_existing_gui_exe_with_the_arguments() {
        let exe = std::env::current_exe().expect("current exe");
        let started = RefCell::new(Vec::new());
        let r = spawn_gui_with(Ok(exe), &["gui"], |a| {
            started.borrow_mut().push(a.join(" "));
            Ok(())
        });
        assert_eq!(r, Ok(()));
        assert_eq!(*started.borrow(), ["gui".to_owned()]);
    }

    #[test]
    fn spawn_gui_with_names_a_missing_gui_exe_and_starts_nothing() {
        let exe = PathBuf::from(r"C:\no\such\dir\shattered-islands-gui.exe");
        let r = spawn_gui_with(Ok(exe), &[], |_| panic!("must not start a missing exe"));
        assert_eq!(
            r,
            Err(r"C:\no\such\dir\shattered-islands-gui.exe not found".to_owned())
        );
    }

    #[test]
    fn spawn_gui_with_reports_the_os_error_of_a_failed_start_or_lookup() {
        let exe = std::env::current_exe().expect("current exe");
        let r = spawn_gui_with(Ok(exe), &[], |_| {
            Err(std::io::Error::from_raw_os_error(193))
        });
        assert_eq!(r, Err("os error 193".to_owned()));
        let r = spawn_gui_with(Err(std::io::Error::from_raw_os_error(5)), &[], |_| Ok(()));
        assert_eq!(r, Err("os error 5".to_owned()));
    }
}
