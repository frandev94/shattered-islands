//! Start at sign-in: one per-user value under `HKCU\...\Run` (no admin rights). The registry is the
//! only source of truth: nothing is copied to `settings.json`, and the panel and the tray both read
//! it each time they show it. Task Manager's "Disabled" switch lives in `StartupApproved\Run`; the
//! pure parts (names, quoting, blob parsing, classification, Scoop path mapping) import no `windows` types.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_BINARY, REG_EXPAND_SZ, REG_NONE,
    REG_OPEN_CREATE_OPTIONS, REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::HSTRING;

use crate::win32::{Result, Win32Error};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const APPROVED_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const BASE_NAME: &str = "Shattered Islands";
/// Compat: Run value name before the rename; moved to [`BASE_NAME`] by [`migrate_legacy`].
const LEGACY_BASE_NAME: &str = "Borderless Shatter";

/// What the registry says about starting this exe at sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Autostart {
    Off,
    On,
    /// The Run value exists but starts another copy of the program (its path, unquoted).
    OnOtherPath(String),
    /// Task Manager's Startup tab turned the entry off.
    DisabledByWindows,
}

/// Run value name under `base`; an instance suffix keeps isolated instances off the real entry.
fn value_name(base: &str, suffix: Option<&str>) -> String {
    match suffix {
        Some(s) => format!("{base} ({s})"),
        None => base.to_owned(),
    }
}

/// What to do with the Run values found at start.
#[derive(Debug, PartialEq, Eq)]
enum RunFix {
    /// Nothing to fix.
    Keep,
    /// A pre-rename value exists: write the new one and drop the old.
    MoveLegacy,
    /// The value starts the console exe, which a shell would wait for: start the GUI exe instead.
    RewriteToGui,
}

/// `legacy` is the pre-rename Run value, `current` the one under the current name (both unquoted
/// commands as stored).
fn run_fix(legacy: Option<&str>, current: Option<&str>) -> RunFix {
    if legacy.is_some() {
        RunFix::MoveLegacy
    } else if current.is_some_and(|c| {
        Path::new(stored_exe(c))
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("shattered-islands.exe"))
    }) {
        RunFix::RewriteToGui
    } else {
        RunFix::Keep
    }
}

fn command_line(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

/// Scoop keeps each version in `<root>\apps\<app>\<version>\` and points `<root>\apps\<app>\current` at the
/// newest one. The `current` twin of a versioned Scoop path; `None` for any other path.
fn scoop_current(exe: &Path) -> Option<PathBuf> {
    let version = exe.parent()?;
    let app = version.parent()?;
    let is = |p: &Path, name: &str| p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(name));
    if !is(app.parent()?, "apps") || is(version, "current") {
        return None;
    }
    Some(app.join("current").join(exe.file_name()?))
}

/// The path the Run entry stores for `exe`: the Scoop `current` twin when `exists` confirms it, so the
/// entry survives `scoop update` (which stops using the old version folder; `scoop cleanup` deletes it);
/// otherwise `exe` itself.
fn autostart_exe(exe: &Path, exists: impl Fn(&Path) -> bool) -> PathBuf {
    scoop_current(exe)
        .filter(|current| exists(current))
        .unwrap_or_else(|| exe.to_path_buf())
}

/// `StartupApproved` blob: the first byte is odd when the user disabled the entry.
fn approved_disabled(blob: &[u8]) -> bool {
    blob.first().is_some_and(|b| b & 1 == 1)
}

/// The executable path inside a stored command (quoted or bare).
fn stored_exe(stored: &str) -> &str {
    let s = stored.trim();
    match s.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(rest),
        None => s,
    }
}

fn classify(stored: Option<&str>, disabled: bool, exe: &Path) -> Autostart {
    let Some(stored) = stored else {
        return Autostart::Off;
    };
    if disabled {
        return Autostart::DisabledByWindows;
    }
    // Extra arguments after our own path still start this exe, so they count as On. Under Scoop the
    // entry may name the `current` twin of this versioned exe: that is the same copy.
    let stored_path = stored_exe(stored).to_lowercase();
    let is_stored = |p: &Path| p.display().to_string().to_lowercase() == stored_path;
    if is_stored(exe) || scoop_current(exe).is_some_and(|current| is_stored(&current)) {
        Autostart::On
    } else {
        Autostart::OnOtherPath(stored_exe(stored).to_owned())
    }
}

fn current_name() -> String {
    // An invalid suffix already stopped every entry point; treating it as unset is unreachable.
    let suffix = crate::ipc::pipe::instance_suffix().ok().flatten();
    value_name(BASE_NAME, suffix.as_deref())
}

fn call_err(call: &'static str, source: windows::core::Error) -> Win32Error {
    Win32Error::Call { call, source }
}

/// Owned registry key, closed on drop.
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by us and is closed exactly once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

/// Opens (or, with `create`, makes) a subkey of HKCU. `None` = the key does not exist.
/// This is the only door to the registry: `cargo test` never goes through it.
fn open(subkey: &str, create: bool, access: REG_SAM_FLAGS) -> Result<Option<Key>> {
    if cfg!(test) {
        let denied = windows::core::Error::from(ERROR_ACCESS_DENIED.to_hresult());
        return Err(call_err("registry (unreachable under cfg(test))", denied));
    }
    let path = HSTRING::from(subkey);
    let mut key = HKEY::default();
    // SAFETY: `path` is a NUL-terminated wide string and `key` a valid out pointer.
    let r = unsafe {
        if create {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &path,
                None,
                None,
                REG_OPEN_CREATE_OPTIONS(0),
                access,
                None,
                &mut key,
                None,
            )
        } else {
            RegOpenKeyExW(HKEY_CURRENT_USER, &path, None, access, &mut key)
        }
    };
    if r == ERROR_FILE_NOT_FOUND && !create {
        return Ok(None);
    }
    let call = if create {
        "RegCreateKeyExW"
    } else {
        "RegOpenKeyExW"
    };
    r.ok().map_err(|e| call_err(call, e))?;
    Ok(Some(Key(key)))
}

/// The value types we accept: the Run command is text, the StartupApproved mark is binary.
#[derive(Clone, Copy)]
enum ValueKind {
    Text,
    Binary,
}

impl ValueKind {
    fn accepts(self, ty: REG_VALUE_TYPE) -> bool {
        match self {
            // Not expanded: we only compare it with the path we wrote as REG_SZ.
            Self::Text => ty == REG_SZ || ty == REG_EXPAND_SZ,
            Self::Binary => ty == REG_BINARY,
        }
    }
}

/// Raw bytes of a value; `None` when the key or value is absent, or has a type of the wrong kind.
fn read_value(subkey: &str, name: &str, kind: ValueKind) -> Result<Option<Vec<u8>>> {
    let Some(key) = open(subkey, false, KEY_QUERY_VALUE)? else {
        return Ok(None);
    };
    let name = HSTRING::from(name);
    let mut len = 0u32;
    // SAFETY: size query only: no data pointer, `len` is a valid out pointer.
    let r = unsafe { RegQueryValueExW(key.0, &name, None, None, None, Some(&mut len)) };
    if r == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    r.ok().map_err(|e| call_err("RegQueryValueExW", e))?;
    let mut buf = vec![0u8; len as usize];
    let mut ty = REG_NONE;
    // SAFETY: `buf` holds `len` bytes, which the call may overwrite and shrink in `len`;
    // `ty` is a valid out pointer.
    let r = unsafe {
        RegQueryValueExW(
            key.0,
            &name,
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr()),
            Some(&mut len),
        )
    };
    r.ok().map_err(|e| call_err("RegQueryValueExW", e))?;
    if !kind.accepts(ty) {
        return Ok(None);
    }
    buf.truncate(len as usize);
    Ok(Some(buf))
}

fn delete_value(subkey: &str, name: &str) -> Result<()> {
    let Some(key) = open(subkey, false, KEY_SET_VALUE)? else {
        return Ok(());
    };
    // SAFETY: `key` is open with KEY_SET_VALUE and the name is a NUL-terminated wide string.
    let r = unsafe { RegDeleteValueW(key.0, &HSTRING::from(name)) };
    if r == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    r.ok().map_err(|e| call_err("RegDeleteValueW", e))
}

fn write_value(subkey: &str, name: &str, ty: REG_VALUE_TYPE, bytes: &[u8]) -> Result<()> {
    let Some(key) = open(subkey, true, KEY_SET_VALUE)? else {
        let missing = windows::core::Error::from(ERROR_FILE_NOT_FOUND.to_hresult());
        return Err(call_err("RegCreateKeyExW", missing));
    };
    // SAFETY: `key` is open with KEY_SET_VALUE; `bytes` is the value's data of type `ty`.
    let r = unsafe { RegSetValueExW(key.0, &HSTRING::from(name), None, ty, Some(bytes)) };
    r.ok().map_err(|e| call_err("RegSetValueExW", e))
}

fn write_string(subkey: &str, name: &str, data: &str) -> Result<()> {
    let bytes: Vec<u8> = data
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    write_value(subkey, name, REG_SZ, &bytes)
}

fn utf16_string(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16_lossy(&units)
        .trim_end_matches('\0')
        .to_owned()
}

/// Reads the registry: does it start this exe at sign-in, and did Windows disable it?
/// A value of the wrong type under our name is foreign to us: Windows cannot run it as a command
/// and ignores it as an approval mark, so it counts as absent (`enable` then replaces it).
pub fn status() -> Result<Autostart> {
    let name = current_name();
    let stored = read_value(RUN_KEY, &name, ValueKind::Text)?.map(|b| utf16_string(&b));
    let disabled =
        read_value(APPROVED_KEY, &name, ValueKind::Binary)?.is_some_and(|b| approved_disabled(&b));
    Ok(classify_for_gui(stored.as_deref(), disabled))
}

/// [`classify`] for the GUI exe: it is what the Run entry must start.
fn classify_for_gui(stored: Option<&str>, disabled: bool) -> Autostart {
    classify(stored, disabled, &crate::gui_exe().unwrap_or_default())
}

/// What the Run entry stores: the GUI exe, as its Scoop `current` twin when that exists.
fn entry_command() -> Result<String> {
    let gui = crate::gui_exe().map_err(|e| call_err("current_exe", e.into()))?;
    Ok(command_line(&autostart_exe(&gui, Path::exists)))
}

/// Starts the GUI exe at sign-in. Also clears Task Manager's "Disabled" mark: the choice made here wins.
pub fn enable() -> Result<()> {
    let name = current_name();
    write_string(RUN_KEY, &name, &entry_command()?)?;
    delete_value(APPROVED_KEY, &name)
}

pub fn disable() -> Result<()> {
    let name = current_name();
    delete_value(RUN_KEY, &name)?;
    delete_value(APPROVED_KEY, &name)
}

/// Fixes the Run entries left by an older version at start: moves a pre-rename entry
/// (`Borderless Shatter[ (<s>)]`) to the new name (the new Run value starts the GUI exe, Task
/// Manager's approval mark follows, then the old value and mark go), and points a value that starts
/// the console exe at the GUI exe (the approval mark stays). The user's start-at-sign-in choice
/// survives both.
pub fn migrate_legacy() -> Result<()> {
    let suffix = crate::ipc::pipe::instance_suffix().ok().flatten();
    let old = value_name(LEGACY_BASE_NAME, suffix.as_deref());
    let new = value_name(BASE_NAME, suffix.as_deref());
    let legacy = read_value(RUN_KEY, &old, ValueKind::Text)?.map(|b| utf16_string(&b));
    let current = read_value(RUN_KEY, &new, ValueKind::Text)?.map(|b| utf16_string(&b));
    let fix = run_fix(legacy.as_deref(), current.as_deref());
    if fix == RunFix::Keep {
        return Ok(());
    }
    write_string(RUN_KEY, &new, &entry_command()?)?;
    if fix == RunFix::RewriteToGui {
        return Ok(());
    }
    if let Some(blob) = read_value(APPROVED_KEY, &old, ValueKind::Binary)? {
        write_value(APPROVED_KEY, &new, REG_BINARY, &blob)?;
    }
    delete_value(RUN_KEY, &old)?;
    delete_value(APPROVED_KEY, &old)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Registry::{REG_DWORD, REG_MULTI_SZ, REG_QWORD};

    fn exe() -> PathBuf {
        PathBuf::from(r"C:\Games\Tools\shattered-islands.exe")
    }

    fn scoop_versioned() -> PathBuf {
        PathBuf::from(r"C:\Users\u\scoop\apps\shattered-islands\0.2.16\shattered-islands.exe")
    }

    fn scoop_current_path() -> PathBuf {
        PathBuf::from(r"C:\Users\u\scoop\apps\shattered-islands\current\shattered-islands.exe")
    }

    #[test]
    fn value_name_carries_the_instance_suffix() {
        assert_eq!(value_name(BASE_NAME, None), "Shattered Islands");
        assert_eq!(
            value_name(BASE_NAME, Some("e2e-1")),
            "Shattered Islands (e2e-1)"
        );
        assert_eq!(value_name(LEGACY_BASE_NAME, None), "Borderless Shatter");
        assert_eq!(
            value_name(LEGACY_BASE_NAME, Some("e2e-1")),
            "Borderless Shatter (e2e-1)"
        );
    }

    #[test]
    fn run_fix_moves_a_legacy_value_whatever_the_new_one_holds() {
        let legacy = Some(r#""C:\old\borderless-shatter.exe""#);
        assert_eq!(run_fix(legacy, None), RunFix::MoveLegacy);
        assert_eq!(run_fix(Some(""), None), RunFix::MoveLegacy);
        let console = Some(r#""C:\x\shattered-islands.exe""#);
        assert_eq!(run_fix(legacy, console), RunFix::MoveLegacy);
    }

    #[test]
    fn run_fix_keeps_when_there_is_nothing_to_fix() {
        assert_eq!(run_fix(None, None), RunFix::Keep);
        assert_eq!(run_fix(None, Some("")), RunFix::Keep);
        for gui in [
            r#""C:\x\shattered-islands-gui.exe""#,
            r#""C:\x\Shattered-Islands-GUI.EXE" extra"#,
            r"C:\x\shattered-islands-gui.exe",
        ] {
            assert_eq!(run_fix(None, Some(gui)), RunFix::Keep, "{gui}");
        }
        let other = r#""C:\x\other\shattered-islands.exe.bak""#;
        assert_eq!(run_fix(None, Some(other)), RunFix::Keep);
    }

    #[test]
    fn run_fix_points_a_console_exe_value_at_the_gui_exe() {
        for console in [
            r#""C:\Users\u\scoop\apps\shattered-islands\current\shattered-islands.exe""#,
            r#""C:\x\SHATTERED-ISLANDS.EXE" extra"#,
            r"C:\x\shattered-islands.exe",
        ] {
            assert_eq!(
                run_fix(None, Some(console)),
                RunFix::RewriteToGui,
                "{console}"
            );
        }
    }

    #[test]
    fn the_run_entry_starts_the_gui_exe() {
        let gui = crate::gui_exe().expect("gui exe");
        assert_eq!(entry_command().expect("command"), command_line(&gui));
    }

    #[test]
    fn status_is_judged_against_the_gui_exe() {
        let gui = crate::gui_exe().expect("gui exe");
        let gui_cmd = command_line(&gui);
        assert_eq!(classify_for_gui(Some(&gui_cmd), false), Autostart::On);
        let me = std::env::current_exe().expect("current exe");
        let console = command_line(&me);
        assert_eq!(
            classify_for_gui(Some(&console), false),
            Autostart::OnOtherPath(me.display().to_string())
        );
    }

    #[test]
    fn command_line_quotes_the_path() {
        assert_eq!(
            command_line(Path::new(r"C:\Program Files\BS\bs.exe")),
            r#""C:\Program Files\BS\bs.exe""#
        );
    }

    #[test]
    fn approved_blob_odd_first_byte_means_disabled() {
        assert!(!approved_disabled(&[]));
        assert!(!approved_disabled(&[0x02, 0, 0, 0]));
        assert!(!approved_disabled(&[0x06, 0, 0, 0]));
        assert!(approved_disabled(&[0x03, 0, 0, 0]));
        assert!(approved_disabled(&[0x01]));
    }

    #[test]
    fn missing_value_is_off_even_if_marked_disabled() {
        assert_eq!(classify(None, true, &exe()), Autostart::Off);
    }

    #[test]
    fn same_path_is_on_ignoring_case_and_padding() {
        let stored = r#" "c:\games\TOOLS\Shattered-Islands.exe" "#;
        assert_eq!(classify(Some(stored), false, &exe()), Autostart::On);
    }

    #[test]
    fn another_path_reports_that_path_unquoted() {
        let stored = r#""D:\old\bs.exe""#;
        assert_eq!(
            classify(Some(stored), false, &exe()),
            Autostart::OnOtherPath(r"D:\old\bs.exe".to_owned())
        );
    }

    #[test]
    fn extra_arguments_still_start_this_exe() {
        let stored = format!("{} gui", command_line(&exe()));
        assert_eq!(classify(Some(&stored), false, &exe()), Autostart::On);
    }

    #[test]
    fn run_value_must_be_text_and_approval_must_be_binary() {
        for ty in [REG_SZ, REG_EXPAND_SZ] {
            assert!(ValueKind::Text.accepts(ty));
            assert!(!ValueKind::Binary.accepts(ty));
        }
        assert!(ValueKind::Binary.accepts(REG_BINARY));
        for ty in [REG_BINARY, REG_DWORD, REG_MULTI_SZ, REG_QWORD, REG_NONE] {
            assert!(!ValueKind::Text.accepts(ty), "{ty:?}");
        }
        for ty in [REG_DWORD, REG_MULTI_SZ, REG_QWORD, REG_NONE] {
            assert!(!ValueKind::Binary.accepts(ty), "{ty:?}");
        }
    }

    #[test]
    fn windows_disabled_wins_over_a_matching_path() {
        let stored = command_line(&exe());
        assert_eq!(
            classify(Some(&stored), true, &exe()),
            Autostart::DisabledByWindows
        );
    }

    #[test]
    fn utf16_value_drops_the_terminator() {
        let bytes: Vec<u8> = "a b\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(utf16_string(&bytes), "a b");
    }

    #[test]
    fn tests_never_reach_the_real_registry() {
        assert!(status().is_err());
        assert!(enable().is_err());
        assert!(disable().is_err());
    }

    #[test]
    fn scoop_versioned_path_maps_to_its_current_twin() {
        assert_eq!(
            scoop_current(&scoop_versioned()),
            Some(scoop_current_path())
        );
        let upper = PathBuf::from(r"D:\Scoop\APPS\Tool\1.0.0\Tool.exe");
        assert_eq!(
            scoop_current(&upper),
            Some(PathBuf::from(r"D:\Scoop\APPS\Tool\current\Tool.exe"))
        );
    }

    #[test]
    fn other_paths_have_no_current_twin() {
        assert_eq!(scoop_current(&scoop_current_path()), None);
        assert_eq!(scoop_current(&exe()), None);
        assert_eq!(scoop_current(Path::new(r"C:\apps\bs.exe")), None);
        // A nested exe is not the Scoop layout of this app: leave it alone.
        let nested = r"C:\scoop\apps\bs\1.0.0\bin\bs.exe";
        assert_eq!(scoop_current(Path::new(nested)), None);
    }

    #[test]
    fn run_entry_stores_the_current_path_only_when_it_exists() {
        let current = scoop_current_path();
        assert_eq!(autostart_exe(&scoop_versioned(), |p| p == current), current);
        assert_eq!(
            autostart_exe(&scoop_versioned(), |_| false),
            scoop_versioned()
        );
        assert_eq!(autostart_exe(&exe(), |_| true), exe());
    }

    #[test]
    fn current_entry_is_the_same_copy_as_the_versioned_exe() {
        let stored = command_line(&scoop_current_path());
        assert_eq!(
            classify(Some(&stored), false, &scoop_versioned()),
            Autostart::On
        );
    }

    #[test]
    fn another_scoop_app_or_an_old_version_is_another_copy() {
        let other_app = r"C:\Users\u\scoop\apps\other\current\shattered-islands.exe";
        assert_eq!(
            classify(Some(other_app), false, &scoop_versioned()),
            Autostart::OnOtherPath(other_app.to_owned())
        );
        // `scoop update` stops using the old version folder and `scoop cleanup` deletes it: that entry starts an old build or nothing.
        let old = r"C:\Users\u\scoop\apps\shattered-islands\0.2.15\shattered-islands.exe";
        assert_eq!(
            classify(Some(old), false, &scoop_versioned()),
            Autostart::OnOtherPath(old.to_owned())
        );
    }
}
