//! The release exes carry the app icon (`assets/icon/shattered-islands.rc`) and still carry gpui's
//! manifest. Reads the built exes as data files: no process starts, no window opens.

use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{
    FindResourceW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW,
    LoadResource, LockResource, SizeofResource,
};
use windows::Win32::UI::WindowsAndMessaging::{RT_GROUP_ICON, RT_MANIFEST};
use windows::core::{HSTRING, PCWSTR};

/// Pixel widths of the images listed in a GRPICONDIR (6-byte header, then 14-byte entries; a
/// width byte of 0 means 256). Sorted. `None` when the buffer is shorter than its own count.
fn icon_widths(dir: &[u8]) -> Option<Vec<u32>> {
    let count = usize::from(u16::from_le_bytes([*dir.get(4)?, *dir.get(5)?]));
    let mut widths = (0..count)
        .map(|i| {
            dir.get(6 + i * 14)
                .map(|&w| if w == 0 { 256 } else { u32::from(w) })
        })
        .collect::<Option<Vec<_>>>()?;
    widths.sort_unstable();
    Some(widths)
}

/// Frees the data-file module on drop, so a failed assertion does not leak it.
struct Module(HMODULE);

impl Drop for Module {
    fn drop(&mut self) {
        // SAFETY: the handle came from `LoadLibraryExW` and is freed once, here.
        unsafe {
            let _ = FreeLibrary(self.0);
        }
    }
}

/// Bytes of resource `id` of `kind` in the exe at `path`, or `None` when it is absent.
fn resource(path: &str, kind: PCWSTR, id: u16) -> Option<Vec<u8>> {
    // SAFETY: `path` is a valid string; the module is loaded as a data file (no code runs). The
    // resource pointer is only read while `module` is alive, and the bytes are copied out.
    unsafe {
        let module = Module(
            LoadLibraryExW(
                &HSTRING::from(path),
                None,
                LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
            )
            .unwrap_or_else(|e| panic!("cannot load {path}: {e}")),
        );
        let info = FindResourceW(Some(module.0), PCWSTR(usize::from(id) as _), kind);
        if info.is_invalid() {
            return None;
        }
        let size = SizeofResource(Some(module.0), info) as usize;
        let data = LoadResource(Some(module.0), info).expect("LoadResource");
        let ptr = LockResource(data).cast::<u8>();
        Some(std::slice::from_raw_parts(ptr, size).to_vec())
    }
}

#[test]
fn icon_widths_reads_the_directory() {
    let mut dir = vec![0, 0, 1, 0, 2, 0];
    dir.extend([0, 0, 0, 0, 1, 0, 32, 0, 0, 0, 0, 0, 0, 0]); // width byte 0 = 256
    dir.extend([16, 16, 0, 0, 1, 0, 32, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(icon_widths(&dir), Some(vec![16, 256]));
    assert_eq!(icon_widths(&dir[..20]), None);
}

fn assert_carries_icon_and_manifest(exe: &str) {
    let group = resource(exe, RT_GROUP_ICON, 1)
        .unwrap_or_else(|| panic!("{exe} has no RT_GROUP_ICON id 1"));
    assert_eq!(
        icon_widths(&group),
        Some(vec![16, 20, 24, 32, 48, 64, 256]),
        "{exe}: icon sizes"
    );
    assert!(
        resource(exe, RT_MANIFEST, 1).is_some(),
        "{exe} lost its RT_MANIFEST id 1"
    );
}

#[test]
fn console_exe_carries_icon_and_manifest() {
    assert_carries_icon_and_manifest(env!("CARGO_BIN_EXE_shattered-islands"));
}

#[test]
fn gui_exe_carries_icon_and_manifest() {
    assert_carries_icon_and_manifest(env!("CARGO_BIN_EXE_shattered-islands-gui"));
}
