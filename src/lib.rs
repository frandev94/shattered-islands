//! Shattered Islands engine: window state, islands, re-assert guard, profiles, IPC and the
//! resident engine that owns every managed window. `main.rs` only dispatches subcommands.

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
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let write = || {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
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

#[cfg(test)]
mod tests {
    use super::pick_env;
    use std::ffi::OsString;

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
}
