//! One-time copy of the pre-rename data folders (`%APPDATA%` and `%LOCALAPPDATA%` `\BorderlessShatter`)
//! to `\ShatteredIslands`. The old folders are never modified beyond a `MIGRATED.txt` marker, so an
//! older version still running or reinstalled keeps its data.

use std::io;
use std::path::Path;

/// What [`legacy_data`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// There is no old folder: nothing to copy.
    NoLegacy,
    /// The new folder already exists: it wins and is left alone.
    AlreadyMigrated,
    /// The old folder was copied to the new one.
    Copied,
}

const MARKER: &str = "MIGRATED.txt";

/// Copies the regular files of `old` to `new` once. The copy goes to `<new>.migrating` and is
/// renamed into place, so `new` is either absent or complete; a leftover temporary from a crashed
/// run is replaced. Nothing under `old` is moved or deleted.
pub fn legacy_data(old: &Path, new: &Path) -> io::Result<Outcome> {
    if new.try_exists()? {
        return Ok(Outcome::AlreadyMigrated);
    }
    if !old.is_dir() {
        return Ok(Outcome::NoLegacy);
    }
    let mut tmp = new.as_os_str().to_owned();
    tmp.push(".migrating");
    let tmp = std::path::PathBuf::from(tmp);
    match std::fs::remove_dir_all(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let copied = copy_tree(old, &tmp).and_then(|()| std::fs::rename(&tmp, new));
    if let Err(e) = copied {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    // The data is already in place: a marker that cannot be written (e.g. a folder of that name in
    // `old`) must not turn a complete migration into an error.
    if let Err(e) = std::fs::write(
        old.join(MARKER),
        format!(
            "Shattered Islands copied this folder to {} and no longer uses it.\r\nYou may delete this folder.\r\n",
            new.display()
        ),
    ) {
        eprintln!("migrate: {}: {}", old.display(), crate::io_text(&e));
    }
    Ok(Outcome::Copied)
}

/// Recursive copy of regular files and directories; links and other entries are skipped.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &to.join(&name))?;
        } else if kind.is_file() && name != MARKER {
            std::fs::copy(entry.path(), to.join(&name))?;
        }
    }
    Ok(())
}

/// Migrates both data roots at resident / panel start. Skipped while an older resident runs (its
/// `state.json` is still changing); serialised across processes by a named mutex. Failures go to
/// stderr and never stop the start.
pub fn startup() {
    let suffix = crate::ipc::pipe::instance_suffix().ok().flatten();
    if crate::win32::legacy_instance_running(suffix.as_deref()) {
        eprintln!("migrate: an older version is running; its data is copied after it quits");
        return;
    }
    let run = || {
        for var in ["APPDATA", "LOCALAPPDATA"] {
            let Some(base) = std::env::var_os(var).filter(|v| !v.is_empty()) else {
                continue;
            };
            let base = std::path::PathBuf::from(base);
            let (old, new) = (base.join(crate::LEGACY_ID), base.join("ShatteredIslands"));
            if let Err(e) = legacy_data(&old, &new) {
                eprintln!("migrate: {}: {}", old.display(), crate::io_text(&e));
            }
        }
    };
    match crate::win32::with_named_mutex(r"Local\ShatteredIslands.Migrate", 30_000, run) {
        Ok(Some(())) => {}
        Ok(None) => eprintln!("migrate: another start is migrating; skipped"),
        Err(e) => eprintln!("migrate: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    /// A fresh `<temp>\si-migrate-<tag>-<nanos>` folder.
    fn root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("si-migrate-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fresh_install_creates_nothing() {
        let r = root("fresh");
        let (old, new) = (r.join("BorderlessShatter"), r.join("ShatteredIslands"));
        assert_eq!(legacy_data(&old, &new).unwrap(), Outcome::NoLegacy);
        assert!(!old.exists() && !new.exists());
        fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn old_only_is_copied_and_marked() {
        let r = root("copy");
        let (old, new) = (r.join("BorderlessShatter"), r.join("ShatteredIslands"));
        fs::create_dir_all(old.join("sub")).unwrap();
        fs::write(old.join("settings.json"), b"{\"a\":1}").unwrap();
        fs::write(old.join("state.json"), b"state").unwrap();
        fs::write(old.join("sub").join("deep.bin"), [0u8, 1, 2]).unwrap();

        assert_eq!(legacy_data(&old, &new).unwrap(), Outcome::Copied);

        assert_eq!(fs::read(new.join("settings.json")).unwrap(), b"{\"a\":1}");
        assert_eq!(fs::read(new.join("state.json")).unwrap(), b"state");
        assert_eq!(
            fs::read(new.join("sub").join("deep.bin")).unwrap(),
            [0, 1, 2]
        );
        assert_eq!(fs::read(old.join("settings.json")).unwrap(), b"{\"a\":1}");
        assert_eq!(
            fs::read(old.join("sub").join("deep.bin")).unwrap(),
            [0, 1, 2]
        );
        let marker = fs::read_to_string(old.join("MIGRATED.txt")).unwrap();
        assert!(marker.contains(&new.display().to_string()), "{marker}");
        assert!(!new.join("MIGRATED.txt").exists());
        assert!(!r.join("ShatteredIslands.migrating").exists());
        fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn both_present_copies_nothing() {
        let r = root("both");
        let (old, new) = (r.join("BorderlessShatter"), r.join("ShatteredIslands"));
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        fs::write(old.join("state.json"), b"old").unwrap();
        fs::write(new.join("state.json"), b"new").unwrap();

        assert_eq!(legacy_data(&old, &new).unwrap(), Outcome::AlreadyMigrated);

        assert_eq!(fs::read(new.join("state.json")).unwrap(), b"new");
        assert!(!old.join("MIGRATED.txt").exists());
        fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn partial_old_copies_only_what_exists() {
        let r = root("partial");
        let (old, new) = (r.join("BorderlessShatter"), r.join("ShatteredIslands"));
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("settings.json"), b"s").unwrap();

        assert_eq!(legacy_data(&old, &new).unwrap(), Outcome::Copied);

        let names: Vec<_> = fs::read_dir(&new)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["settings.json"]);
        fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn leftover_temp_is_replaced() {
        let r = root("temp");
        let (old, new) = (r.join("BorderlessShatter"), r.join("ShatteredIslands"));
        let tmp = r.join("ShatteredIslands.migrating");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("state.json"), b"good").unwrap();
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("junk.bin"), b"half").unwrap();

        assert_eq!(legacy_data(&old, &new).unwrap(), Outcome::Copied);

        assert!(!new.join("junk.bin").exists());
        assert_eq!(fs::read(new.join("state.json")).unwrap(), b"good");
        assert!(!tmp.exists());
        fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn a_marker_inside_old_is_never_copied() {
        let r = root("marker");
        let (old, new) = (r.join("BorderlessShatter"), r.join("ShatteredIslands"));
        fs::create_dir_all(old.join("sub")).unwrap();
        fs::write(old.join("state.json"), b"s").unwrap();
        fs::write(old.join("MIGRATED.txt"), b"stale root marker").unwrap();
        fs::write(old.join("sub").join("MIGRATED.txt"), b"stale nested marker").unwrap();
        fs::write(old.join("sub").join("keep.bin"), b"k").unwrap();

        assert_eq!(legacy_data(&old, &new).unwrap(), Outcome::Copied);

        assert!(!new.join("MIGRATED.txt").exists(), "root marker copied");
        assert!(
            !new.join("sub").join("MIGRATED.txt").exists(),
            "nested marker copied"
        );
        assert_eq!(fs::read(new.join("state.json")).unwrap(), b"s");
        assert_eq!(fs::read(new.join("sub").join("keep.bin")).unwrap(), b"k");
        fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn a_failed_copy_leaves_no_temp_and_no_new_folder_and_old_intact() {
        use std::os::windows::fs::OpenOptionsExt;
        let r = root("fail");
        let (old, new) = (r.join("BorderlessShatter"), r.join("ShatteredIslands"));
        let tmp = r.join("ShatteredIslands.migrating");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("a.json"), b"a").unwrap();
        fs::write(old.join("locked.json"), b"l").unwrap();
        // An exclusive open of one file makes its copy fail with a sharing violation.
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(old.join("locked.json"))
            .unwrap();

        let e = legacy_data(&old, &new).expect_err("the locked file cannot be copied");
        drop(lock);

        assert_eq!(e.raw_os_error(), Some(32), "{e:?}");
        assert!(!tmp.exists(), "the half copy is removed");
        assert!(!new.exists());
        assert!(!old.join("MIGRATED.txt").exists());
        assert_eq!(fs::read(old.join("a.json")).unwrap(), b"a");
        assert_eq!(fs::read(old.join("locked.json")).unwrap(), b"l");
        fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn a_folder_named_like_the_marker_does_not_fail_a_complete_copy() {
        let r = root("markerdir");
        let (old, new) = (r.join("BorderlessShatter"), r.join("ShatteredIslands"));
        fs::create_dir_all(old.join("MIGRATED.txt")).unwrap();
        fs::write(old.join("state.json"), b"s").unwrap();

        assert_eq!(legacy_data(&old, &new).unwrap(), Outcome::Copied);

        assert_eq!(fs::read(new.join("state.json")).unwrap(), b"s");
        fs::remove_dir_all(r).unwrap();
    }
}
