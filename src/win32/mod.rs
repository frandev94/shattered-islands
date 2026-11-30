//! Thin wrappers over the `windows` crate for the app's Win32 calls. Where a wrapper exists, call it
//! instead of the raw API. Modules outside this one that hold their own `unsafe` sites are listed under
//! Unsafe in `AGENTS.md`.

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, LPARAM, LRESULT, RECT,
    SetLastError, WAIT_ABANDONED, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MONITORINFOEXW, MonitorFromRect, MonitorFromWindow,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CreateMutexW, OpenMutexW, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, ReleaseMutex,
    SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
};
use windows::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    DPI_AWARENESS_PER_MONITOR_AWARE, DPI_AWARENESS_SYSTEM_AWARE, DPI_AWARENESS_UNAWARE,
    GetAwarenessFromDpiAwarenessContext, GetDpiForMonitor, GetDpiForWindow,
    GetWindowDpiAwarenessContext, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, EnumWindows, GA_ROOT, GWL_EXSTYLE, GWL_STYLE, GetAncestor,
    GetClassNameW, GetClientRect, GetWindowLongPtrW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, HWND_MESSAGE, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IsIconic,
    IsWindow, IsWindowVisible, IsZoomed, MONITORINFOF_PRIMARY, PostMessageW, RegisterClassW,
    SET_WINDOW_POS_FLAGS, SW_MAXIMIZE, SW_RESTORE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
};
use windows::core::{BOOL, PWSTR, w};

pub use windows::Win32::Foundation::HWND;

use crate::window_state::Rect;

/// The in-memory desktop the mouse-lock calls use under `cfg(test)`.
#[cfg(test)]
pub mod fake;

/// Window procedure of the message-only window.
pub type WndProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

#[derive(Debug, thiserror::Error)]
pub enum Win32Error {
    #[error("{call} failed: {source}")]
    Call {
        call: &'static str,
        #[source]
        source: windows::core::Error,
    },
}

pub type Result<T, E = Win32Error> = std::result::Result<T, E>;

/// FRAMECHANGED | SHOWWINDOW | NOOWNERZORDER | NOSENDCHANGING
pub const SWP_APPLY: u32 = 0x0660;
/// FRAMECHANGED | NOZORDER | NOACTIVATE
pub const SWP_RESTORE: u32 = 0x0034;

pub enum ShowCmd {
    Restore,
    Maximize,
}

fn call_err(call: &'static str, source: windows::core::Error) -> Win32Error {
    Win32Error::Call { call, source }
}

pub fn hwnd_to_isize(h: HWND) -> isize {
    h.0 as isize
}

pub fn hwnd_from_isize(v: isize) -> HWND {
    HWND(v as *mut core::ffi::c_void)
}

/// Reads one window long; a zero result is only an error if the thread's last error is set.
fn get_long(
    h: HWND,
    index: windows::Win32::UI::WindowsAndMessaging::WINDOW_LONG_PTR_INDEX,
    call: &'static str,
) -> Result<u32> {
    // SAFETY: plain FFI calls; `h` may be invalid, which the API reports via last error.
    let (value, err) = unsafe {
        SetLastError(WIN32_ERROR(0));
        let v = GetWindowLongPtrW(h, index);
        (v, GetLastError())
    };
    if value == 0 && err.0 != 0 {
        return Err(call_err(call, windows::core::Error::from(err.to_hresult())));
    }
    Ok(value as u32)
}

pub fn get_styles(h: HWND) -> Result<(u32, u32)> {
    #[cfg(test)]
    if fake::with(|d| d.fail_get_styles) {
        let gone = windows::Win32::Foundation::ERROR_INVALID_WINDOW_HANDLE.to_hresult();
        return Err(call_err(
            "GetWindowLongPtrW(GWL_STYLE)",
            windows::core::Error::from(gone),
        ));
    }
    Ok((
        get_long(h, GWL_STYLE, "GetWindowLongPtrW(GWL_STYLE)")?,
        get_long(h, GWL_EXSTYLE, "GetWindowLongPtrW(GWL_EXSTYLE)")?,
    ))
}

fn set_long(
    h: HWND,
    index: windows::Win32::UI::WindowsAndMessaging::WINDOW_LONG_PTR_INDEX,
    value: u32,
    call: &'static str,
) -> Result<()> {
    // SAFETY: plain FFI calls; failure is signalled by a zero return plus last error.
    let (prev, err) = unsafe {
        SetLastError(WIN32_ERROR(0));
        let p = SetWindowLongPtrW(h, index, value as isize);
        (p, GetLastError())
    };
    if prev == 0 && err.0 != 0 {
        return Err(call_err(call, windows::core::Error::from(err.to_hresult())));
    }
    Ok(())
}

pub fn set_styles(h: HWND, style: u32, exstyle: u32) -> Result<()> {
    set_long(h, GWL_STYLE, style, "SetWindowLongPtrW(GWL_STYLE)")?;
    set_long(h, GWL_EXSTYLE, exstyle, "SetWindowLongPtrW(GWL_EXSTYLE)")
}

fn from_native(r: RECT) -> Rect {
    Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

pub fn window_rect(h: HWND) -> Result<Rect> {
    let mut r = RECT::default();
    // SAFETY: `r` is a valid out pointer for the duration of the call.
    unsafe { GetWindowRect(h, &mut r) }.map_err(|e| call_err("GetWindowRect", e))?;
    Ok(from_native(r))
}

pub fn is_window(h: HWND) -> bool {
    // SAFETY: IsWindow accepts any handle value.
    unsafe { IsWindow(Some(h)) }.as_bool()
}

pub fn is_visible(h: HWND) -> bool {
    // SAFETY: IsWindowVisible accepts any handle value.
    unsafe { IsWindowVisible(h) }.as_bool()
}

pub fn is_zoomed(h: HWND) -> bool {
    // SAFETY: IsZoomed accepts any handle value.
    unsafe { IsZoomed(h) }.as_bool()
}

pub fn is_iconic(h: HWND) -> bool {
    // SAFETY: IsIconic accepts any handle value.
    unsafe { IsIconic(h) }.as_bool()
}

pub fn is_top_level(h: HWND) -> bool {
    // SAFETY: GetAncestor accepts any handle value.
    unsafe { GetAncestor(h, GA_ROOT) == h }
}

pub fn show(h: HWND, cmd: ShowCmd) {
    let c = match cmd {
        ShowCmd::Restore => SW_RESTORE,
        ShowCmd::Maximize => SW_MAXIMIZE,
    };
    // SAFETY: ShowWindow accepts any handle value; the return is the previous visibility, not an error.
    let _ = unsafe { ShowWindow(h, c) };
}

pub fn set_pos(h: HWND, r: Rect, flags: u32) -> Result<()> {
    // SAFETY: plain FFI call with by-value arguments.
    unsafe {
        SetWindowPos(
            h,
            Some(HWND_TOP),
            r.left,
            r.top,
            r.width(),
            r.height(),
            SET_WINDOW_POS_FLAGS(flags),
        )
    }
    .map_err(|e| call_err("SetWindowPos", e))
}

/// Puts the window in the topmost band (`on`) or takes it out, without moving, sizing or
/// activating it. The only way to change `WS_EX_TOPMOST`: `GWL_EXSTYLE` writes ignore it.
pub fn set_topmost(h: HWND, on: bool) -> Result<()> {
    let after = if on { HWND_TOPMOST } else { HWND_NOTOPMOST };
    // SAFETY: plain FFI call with by-value arguments.
    unsafe {
        SetWindowPos(
            h,
            Some(after),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    }
    .map_err(|e| call_err("SetWindowPos", e))
}

// The cursor clip. Under `cfg(test)` these calls (and `foreground_window`, `virtual_screen`) read
// and write the in-memory [`fake`] desktop instead, so a unit test can never confine the real
// cursor.

/// The bounding rectangle of all monitors, in physical pixels (the process is PerMonitorV2):
/// what Windows trims a `ClipCursor` rect to.
#[cfg(not(test))]
pub fn virtual_screen() -> Rect {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    // SAFETY: plain queries.
    let (x, y, w, h) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    Rect {
        left: x,
        top: y,
        right: x.saturating_add(w),
        bottom: y.saturating_add(h),
    }
}

#[cfg(test)]
pub fn virtual_screen() -> Rect {
    fake::with(|d| d.screen)
}

/// The foreground window (a null handle when there is none).
#[cfg(not(test))]
pub fn foreground_window() -> HWND {
    // SAFETY: plain FFI call without arguments.
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }
}

#[cfg(test)]
pub fn foreground_window() -> HWND {
    hwnd_from_isize(fake::with(|d| d.foreground))
}

/// The client area of `h` in screen coordinates.
#[cfg(not(test))]
pub fn client_rect_screen(h: HWND) -> Result<Rect> {
    let mut r = RECT::default();
    // SAFETY: `r` is a valid out pointer.
    unsafe { GetClientRect(h, &mut r) }.map_err(|e| call_err("GetClientRect", e))?;
    let mut origin = windows::Win32::Foundation::POINT::default();
    // SAFETY: `origin` is a valid in/out pointer.
    if !unsafe { windows::Win32::Graphics::Gdi::ClientToScreen(h, &mut origin) }.as_bool() {
        return Err(call_err(
            "ClientToScreen",
            windows::core::Error::from_thread(),
        ));
    }
    Ok(Rect {
        left: origin.x,
        top: origin.y,
        right: origin.x.saturating_add(r.right),
        bottom: origin.y.saturating_add(r.bottom),
    })
}

#[cfg(test)]
pub fn client_rect_screen(h: HWND) -> Result<Rect> {
    let gone = windows::Win32::Foundation::ERROR_INVALID_WINDOW_HANDLE.to_hresult();
    fake::with(|d| d.clients.get(&hwnd_to_isize(h)).copied())
        .ok_or_else(|| call_err("GetClientRect", windows::core::Error::from(gone)))
}

/// The rectangle the cursor is confined to: the whole virtual screen when it is free.
#[cfg(not(test))]
pub fn get_clip_cursor() -> Result<Rect> {
    let mut r = RECT::default();
    // SAFETY: `r` is a valid out pointer.
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetClipCursor(&mut r) }
        .map_err(|e| call_err("GetClipCursor", e))?;
    Ok(from_native(r))
}

#[cfg(test)]
pub fn get_clip_cursor() -> Result<Rect> {
    Ok(fake::with(|d| d.clip))
}

/// Confines the cursor to `r`, or frees it with `None`. The clip is global to the desktop: the
/// caller owns giving it back.
#[cfg(not(test))]
pub fn clip_cursor(r: Option<Rect>) -> Result<()> {
    let native = r.map(|r| RECT {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    });
    // SAFETY: the pointer, when present, is valid for the duration of the call.
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::ClipCursor(native.as_ref().map(std::ptr::from_ref))
    }
    .map_err(|e| call_err("ClipCursor", e))
}

#[cfg(test)]
pub fn clip_cursor(r: Option<Rect>) -> Result<()> {
    fake::with(|d| {
        let probed = d.probe.as_ref().map(|p| std::fs::read_to_string(p).ok());
        if d.fail_clip {
            let denied = windows::Win32::Foundation::ERROR_ACCESS_DENIED.to_hresult();
            return Err(call_err("ClipCursor", windows::core::Error::from(denied)));
        }
        d.probed.extend(probed);
        d.clip_calls.push(r);
        // Like Windows: only the part on the virtual screen stays.
        d.clip = r.map_or(fake::SCREEN, |r| Rect {
            left: r.left.max(fake::SCREEN.left),
            top: r.top.max(fake::SCREEN.top),
            right: r.right.min(fake::SCREEN.right),
            bottom: r.bottom.min(fake::SCREEN.bottom),
        });
        Ok(())
    })
}

fn monitor_rect(m: HMONITOR) -> Result<Rect> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a valid MONITORINFO with cbSize set.
    if !unsafe { GetMonitorInfoW(m, &mut info) }.as_bool() {
        return Err(call_err(
            "GetMonitorInfoW",
            windows::core::Error::from_thread(),
        ));
    }
    Ok(from_native(info.rcMonitor))
}

pub fn monitor_rect_of(h: HWND) -> Result<Rect> {
    // SAFETY: DEFAULTTONEAREST always returns a valid monitor.
    let m = unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) };
    monitor_rect(m)
}

unsafe extern "system" fn collect_monitor(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
    // SAFETY: `data` is the `&mut Vec<HMONITOR>` passed by `monitors`, alive during enumeration.
    let list = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
    list.push(m);
    BOOL(1)
}

/// Monitors in `EnumDisplayMonitors` order with GDI device name, primary flag and effective DPI.
pub fn monitors() -> Result<Vec<crate::islands::MonitorInfo>> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: the pointer outlives the synchronous enumeration and matches the callback's cast.
    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect_monitor),
            LPARAM(&mut handles as *mut _ as isize),
        )
    };
    if !ok.as_bool() {
        return Err(call_err(
            "EnumDisplayMonitors",
            windows::core::Error::from_thread(),
        ));
    }
    handles
        .into_iter()
        .enumerate()
        .map(|(index, m)| {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            // SAFETY: MONITORINFOEXW starts with a MONITORINFO and cbSize announces the larger struct.
            let ok =
                unsafe { GetMonitorInfoW(m, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) };
            if !ok.as_bool() {
                return Err(call_err(
                    "GetMonitorInfoW",
                    windows::core::Error::from_thread(),
                ));
            }
            let name_len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let dpi = monitor_dpi(m);
            Ok(crate::islands::MonitorInfo {
                index,
                device: String::from_utf16_lossy(&info.szDevice[..name_len]),
                rect: from_native(info.monitorInfo.rcMonitor),
                dpi,
                primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            })
        })
        .collect()
}

/// Effective DPI of monitor `m`; 96 (100 %) if it cannot be read.
fn monitor_dpi(m: HMONITOR) -> u32 {
    let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
    // SAFETY: both out pointers are valid for the call.
    match unsafe { GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) } {
        Ok(()) if dpi_x != 0 => dpi_x,
        _ => 96,
    }
}

/// Effective DPI of the monitor that holds most of `r` (the nearest one if none does). Unlike
/// [`dpi_of`], this is the real scale even for a DPI-unaware window, whose own DPI reads 96.
pub fn monitor_dpi_at(r: Rect) -> u32 {
    let native = RECT {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    };
    // SAFETY: `native` is a valid RECT for the call; DEFAULTTONEAREST always returns a monitor.
    monitor_dpi(unsafe { MonitorFromRect(&native, MONITOR_DEFAULTTONEAREST) })
}

/// Process id that owns window `h` (0 if the window is gone).
pub fn window_pid(h: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out pointer.
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

/// Reads a UTF-16 string through `read` (title/class getters); empty on failure.
fn read_text(read: impl FnOnce(&mut [u16]) -> i32) -> String {
    let mut units = vec![0u16; 512];
    let n = read(&mut units).clamp(0, units.len() as i32) as usize;
    String::from_utf16_lossy(&units[..n])
}

pub fn window_title(h: HWND) -> String {
    // SAFETY: the buffer is writable for its whole length during the call.
    read_text(|buf| unsafe { GetWindowTextW(h, buf) })
}

pub fn window_class(h: HWND) -> String {
    // SAFETY: the buffer is writable for its whole length during the call.
    read_text(|buf| unsafe { GetClassNameW(h, buf) })
}

/// Client area size in physical pixels.
pub fn client_size(h: HWND) -> Result<(i32, i32)> {
    let mut r = RECT::default();
    // SAFETY: `r` is a valid out pointer.
    unsafe { GetClientRect(h, &mut r) }.map_err(|e| call_err("GetClientRect", e))?;
    Ok((r.right - r.left, r.bottom - r.top))
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DpiAwareness {
    Unaware,
    System,
    PerMonitor,
    PerMonitorV2,
    Unknown,
}

pub fn dpi_awareness_of(h: HWND) -> DpiAwareness {
    // SAFETY: plain FFI calls with by-value arguments; a null context yields INVALID/Unknown.
    unsafe {
        let ctx = GetWindowDpiAwarenessContext(h);
        if ctx.0.is_null() {
            return DpiAwareness::Unknown;
        }
        if AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).as_bool() {
            return DpiAwareness::PerMonitorV2;
        }
        match GetAwarenessFromDpiAwarenessContext(ctx) {
            a if a == DPI_AWARENESS_UNAWARE => DpiAwareness::Unaware,
            a if a == DPI_AWARENESS_SYSTEM_AWARE => DpiAwareness::System,
            a if a == DPI_AWARENESS_PER_MONITOR_AWARE => DpiAwareness::PerMonitor,
            _ => DpiAwareness::Unknown,
        }
    }
}

/// DPI of the window (0 if the window is invalid).
pub fn dpi_of(h: HWND) -> u32 {
    // SAFETY: plain FFI call with a by-value argument.
    unsafe { GetDpiForWindow(h) }
}

/// Whether process `pid` runs elevated; `None` if its token cannot be queried.
pub fn is_elevated(pid: u32) -> Option<bool> {
    // SAFETY: plain FFI call; the guard closes the handle.
    let process =
        OwnedHandle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut token = HANDLE::default();
    // SAFETY: `token` is a valid out pointer; the guard below closes it.
    unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) }.ok()?;
    let token = OwnedHandle(token);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    // SAFETY: the buffer is a TOKEN_ELEVATION of the announced size.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut core::ffi::c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    }
    .ok()?;
    Some(elevation.TokenIsElevated != 0)
}

/// Closes the wrapped kernel handle on drop.
pub struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful Win32 call and is closed only here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// File name (no directory) of the executable that owns window `h`.
pub fn process_name_of(h: HWND) -> Result<String> {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out pointer.
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    // SAFETY: plain FFI call; the guard closes the handle.
    let process = OwnedHandle(
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .map_err(|e| call_err("OpenProcess", e))?,
    );
    let mut units = vec![0u16; 1024];
    let mut len = units.len() as u32;
    // SAFETY: `units` has `len` writable u16 slots and outlives the call.
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(units.as_mut_ptr()),
            &mut len,
        )
    }
    .map_err(|e| call_err("QueryFullProcessImageNameW", e))?;
    let full = String::from_utf16_lossy(&units[..len as usize]);
    Ok(std::path::Path::new(&full)
        .file_name()
        .map_or_else(|| full.clone(), |n| n.to_string_lossy().into_owned()))
}

unsafe extern "system" fn collect_window(h: HWND, data: LPARAM) -> BOOL {
    // SAFETY: `data` is the `&mut Vec<HWND>` passed by `top_level_windows`, alive during enumeration.
    let list = unsafe { &mut *(data.0 as *mut Vec<HWND>) };
    list.push(h);
    BOOL(1)
}

pub fn top_level_windows() -> Result<Vec<HWND>> {
    let mut list: Vec<HWND> = Vec::new();
    // SAFETY: the pointer outlives the synchronous enumeration and matches the callback's cast.
    unsafe { EnumWindows(Some(collect_window), LPARAM(&mut list as *mut _ as isize)) }
        .map_err(|e| call_err("EnumWindows", e))?;
    Ok(list)
}

/// Registers the message-only window class and creates the window on the calling thread.
pub fn create_message_window(proc: WndProc) -> Result<HWND> {
    let class = w!("ShatteredIslands.MessageWindow");
    // SAFETY: no preconditions; null name = the current executable.
    let module = unsafe { GetModuleHandleW(None) }.map_err(|e| call_err("GetModuleHandleW", e))?;
    let instance = HINSTANCE(module.0);
    let wc = WNDCLASSW {
        lpfnWndProc: Some(proc),
        hInstance: instance,
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: `wc` is fully initialised and the class name is a static literal.
    if unsafe { RegisterClassW(&wc) } == 0 {
        return Err(call_err(
            "RegisterClassW",
            windows::core::Error::from_thread(),
        ));
    }
    // SAFETY: the class was registered just above; HWND_MESSAGE makes a message-only window.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        )
    }
    .map_err(|e| call_err("CreateWindowExW", e))
}

pub fn def_window_proc(h: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: forwards the arguments of the window procedure unchanged.
    unsafe { DefWindowProcW(h, msg, wparam, lparam) }
}

/// Queues `msg` on the window's own thread; unlike a thread message it is never lost in modal loops.
pub fn post_message(h: HWND, msg: u32, wparam: usize) -> Result<()> {
    post_message_lparam(h, msg, wparam, 0)
}

/// Like `post_message` but also carries an `lparam`.
pub fn post_message_lparam(h: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<()> {
    // SAFETY: plain FFI call with by-value arguments.
    unsafe { PostMessageW(Some(h), msg, WPARAM(wparam), LPARAM(lparam)) }
        .map_err(|e| call_err("PostMessageW", e))
}

/// One-shot-by-convention timer: the owner kills it when `WM_TIMER` arrives.
#[cfg(not(test))]
pub fn set_timer(h: HWND, id: usize, delay_ms: u32) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::SetTimer;
    // SAFETY: plain FFI call; no timer callback is installed.
    if unsafe { SetTimer(Some(h), id, delay_ms, None) } == 0 {
        return Err(call_err("SetTimer", windows::core::Error::from_thread()));
    }
    Ok(())
}

#[cfg(test)]
pub fn set_timer(_h: HWND, id: usize, delay_ms: u32) -> Result<()> {
    fake::with(|d| {
        d.timer_sets.push(id);
        d.timers.insert(id, delay_ms)
    });
    Ok(())
}

#[cfg(not(test))]
pub fn kill_timer(h: HWND, id: usize) {
    use windows::Win32::UI::WindowsAndMessaging::KillTimer;
    // SAFETY: plain FFI call; killing an unknown timer only fails harmlessly.
    let _ = unsafe { KillTimer(Some(h), id) };
}

#[cfg(test)]
pub fn kill_timer(_h: HWND, id: usize) {
    fake::with(|d| {
        d.timer_kills.push(id);
        d.timers.remove(&id)
    });
}

/// Takes the per-user single-instance mutex of instance `suffix` (already validated, see
/// [`crate::ipc::pipe::instance_suffix`]). `Ok(None)` means another instance already holds it;
/// otherwise keep the returned guard alive for the whole process.
pub fn acquire_single_instance(suffix: Option<&str>) -> Result<Option<OwnedHandle>> {
    let name: Vec<u16> = single_instance_name("ShatteredIslands", suffix)
        .encode_utf16()
        .chain([0])
        .collect();
    // SAFETY: `name` is NUL-terminated and outlives the call; default security attributes.
    let mutex = unsafe { CreateMutexW(None, false, windows::core::PCWSTR(name.as_ptr())) }
        .map_err(|e| call_err("CreateMutexW", e))?;
    let guard = OwnedHandle(mutex);
    // SAFETY: read straight after CreateMutexW, before any other call can overwrite it.
    let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    Ok((!exists).then_some(guard))
}

/// `Local\<base>.SingleInstance[.<suffix>]`, the resident's mutex name. `base` is the product id.
fn single_instance_name(base: &str, suffix: Option<&str>) -> String {
    match suffix {
        Some(s) => format!("Local\\{base}.SingleInstance.{s}"),
        None => format!("Local\\{base}.SingleInstance"),
    }
}

/// Whether `OpenMutexW` failing with `code` still means the mutex exists: only not-found means
/// absent; access denied (an elevated holder) and anything else means it is there.
fn exists_from_open_error(code: windows::core::HRESULT) -> bool {
    code != windows::Win32::Foundation::ERROR_FILE_NOT_FOUND.to_hresult()
}

/// Whether the named mutex exists (held by any process). Opens it without creating it.
pub fn mutex_exists(name: &str) -> bool {
    // SAFETY: the wide-string name is NUL-terminated by HSTRING and outlives the call.
    match unsafe {
        OpenMutexW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            &windows::core::HSTRING::from(name),
        )
    } {
        Ok(h) => {
            drop(OwnedHandle(h));
            true
        }
        Err(e) => exists_from_open_error(e.code()),
    }
}

/// Whether a pre-rename resident of instance `suffix` is running (it holds its single-instance mutex).
pub fn legacy_instance_running(suffix: Option<&str>) -> bool {
    mutex_exists(&single_instance_name(crate::LEGACY_ID, suffix))
}

/// Runs `f` while holding the named mutex, waiting up to `timeout_ms` for it. `Ok(None)` = it stayed
/// held by another process (`f` did not run). A mutex abandoned by a crashed holder is taken over.
pub fn with_named_mutex<T>(
    name: &str,
    timeout_ms: u32,
    f: impl FnOnce() -> T,
) -> Result<Option<T>> {
    // SAFETY: the wide-string name is NUL-terminated by HSTRING and outlives the call.
    let mutex = unsafe { CreateMutexW(None, false, &windows::core::HSTRING::from(name)) }
        .map_err(|e| call_err("CreateMutexW", e))?;
    let guard = OwnedHandle(mutex);
    // SAFETY: `guard` holds a valid mutex handle for the whole call.
    let waited = unsafe { WaitForSingleObject(guard.0, timeout_ms) };
    match waited {
        WAIT_OBJECT_0 | WAIT_ABANDONED => {
            let out = f();
            // SAFETY: this thread owns the mutex after the successful wait above.
            let _ = unsafe { ReleaseMutex(guard.0) };
            Ok(Some(out))
        }
        WAIT_TIMEOUT => Ok(None),
        WAIT_FAILED => Err(call_err(
            "WaitForSingleObject",
            windows::core::Error::from_thread(),
        )),
        // Unreachable: only a single, non-APC wait on a mutex was requested.
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_not_found_open_error_means_the_mutex_is_absent() {
        use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND};
        assert!(!exists_from_open_error(ERROR_FILE_NOT_FOUND.to_hresult()));
        // An elevated resident's mutex cannot be opened by a normal process, but it exists.
        assert!(exists_from_open_error(ERROR_ACCESS_DENIED.to_hresult()));
    }

    #[test]
    fn single_instance_name_for_both_ids_and_suffixes() {
        assert_eq!(
            single_instance_name("ShatteredIslands", None),
            r"Local\ShatteredIslands.SingleInstance"
        );
        assert_eq!(
            single_instance_name("ShatteredIslands", Some("e2e-1")),
            r"Local\ShatteredIslands.SingleInstance.e2e-1"
        );
        assert_eq!(
            single_instance_name(crate::LEGACY_ID, None),
            r"Local\BorderlessShatter.SingleInstance"
        );
        assert_eq!(
            single_instance_name(crate::LEGACY_ID, Some("e2e-1")),
            r"Local\BorderlessShatter.SingleInstance.e2e-1"
        );
    }

    #[test]
    fn named_mutex_exists_only_while_held_and_runs_the_closure() {
        let name = format!("Local\\si-test-mutex-{}", std::process::id());
        assert!(!mutex_exists(&name));
        let ran = with_named_mutex(&name, 1000, || {
            assert!(mutex_exists(&name));
            7
        });
        assert_eq!(ran.unwrap(), Some(7));
        assert!(!mutex_exists(&name), "the handle is closed afterwards");
    }

    #[test]
    fn named_mutex_held_by_another_thread_times_out() {
        let name = format!("Local\\si-test-mutex-held-{}", std::process::id());
        let (held, release) = (
            std::sync::Arc::new(std::sync::Barrier::new(2)),
            std::sync::Arc::new(std::sync::Barrier::new(2)),
        );
        let t = {
            let (name, held, release) = (name.clone(), held.clone(), release.clone());
            std::thread::spawn(move || {
                with_named_mutex(&name, 1000, || {
                    held.wait();
                    release.wait();
                })
                .unwrap()
            })
        };
        held.wait();
        assert_eq!(with_named_mutex(&name, 50, || ()).unwrap(), None);
        release.wait();
        assert_eq!(t.join().unwrap(), Some(()));
    }

    /// A mutex name unique to this process and call.
    fn unique_mutex(tag: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        format!("Local\\si-test-{tag}-{}-{nanos}", std::process::id())
    }

    #[test]
    fn named_mutex_abandoned_by_a_dead_owner_is_taken_over() {
        let name = unique_mutex("abandoned");
        let owner = name.clone();
        // The owner thread takes the mutex and exits without releasing; its raw handle is never
        // closed, so the mutex object lives on, abandoned.
        std::thread::spawn(move || {
            // SAFETY: the name is NUL-terminated by HSTRING and outlives the calls.
            unsafe {
                let m = CreateMutexW(None, false, &windows::core::HSTRING::from(owner.as_str()))
                    .expect("create");
                assert_eq!(WaitForSingleObject(m, 1000), WAIT_OBJECT_0);
            }
        })
        .join()
        .expect("owner thread");

        assert_eq!(with_named_mutex(&name, 1000, || 9).unwrap(), Some(9));
    }

    #[test]
    fn named_mutex_is_released_when_the_closure_returns() {
        let name = unique_mutex("released");
        // Keeps the mutex object alive after `with_named_mutex` closes its own handle, so only an
        // explicit release can free it.
        // SAFETY: the name is NUL-terminated by HSTRING and outlives the call.
        let _keeper = OwnedHandle(
            unsafe { CreateMutexW(None, false, &windows::core::HSTRING::from(name.as_str())) }
                .expect("create"),
        );
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (stay_tx, stay_rx) = std::sync::mpsc::channel::<()>();
        let t = {
            let name = name.clone();
            std::thread::spawn(move || {
                with_named_mutex(&name, 1000, || ()).unwrap();
                done_tx.send(()).unwrap();
                // Stays alive: a dead owner would abandon the mutex and hide a missing release.
                let _ = stay_rx.recv();
            })
        };
        done_rx.recv().unwrap();

        assert_eq!(with_named_mutex(&name, 0, || 1).unwrap(), Some(1));

        stay_tx.send(()).unwrap();
        t.join().unwrap();
    }
}
