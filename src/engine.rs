//! Resident engine: owns the original state of every managed window (exact restore), resolves
//! targets (islands, monitors, `game_resolution`), runs the re-assert guard and answers IPC
//! requests. Single-threaded: everything here runs on the message-loop thread; the pipe thread
//! only enqueues requests (`WM_SHATTER_IPC`) and waits for the reply on a channel.
//!
//! Nothing blocks: apply replies after the settle window and `diagnose` after `observe_ms`, both
//! driven by one periodic `SetTimer` tick that only runs while some operation is in flight.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Instant;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::WM_TIMER;

use crate::diagnose::{self, Sample, Sampler, WriteMark};
use crate::guard::{self, Action, Decision, Guard, GuardConfig, Observation, SkipReason};
use crate::ipc::{
    self, ApplyParams, ApplyResult, ClientSize, DiagnoseParams, DiagnoseResult, ErrorBody,
    ErrorCode, GetProfilesParams, GetProfilesResult, HelloParams, HelloResult, Id, IslandInfo,
    LayoutInfo, ListIslandsParams, ListIslandsResult, ListWindowsParams, ListWindowsResult,
    MAX_DELAY_MS, PENDING_GRACE_MS, PlaceParams, Request, Response, RestoreAllParams,
    RestoreAllResult, RestoreFailure, RestoreParams, RestoreResult, SetProfilesParams,
    SetProfilesResult, TimelineEntry, TimelineSource, WindowInfo, WindowMonitor, WindowRef,
};
use crate::islands::{self, IslandError, Layout, MonitorSel, Size};
use crate::profiles::{self, Profile, ProfileError, ProfileFile, ProfileKey, Warning};
use crate::state_store::{StateStore, Stored, StoredEntry};
use crate::watcher;
use crate::win32::{self, HWND, ShowCmd, Win32Error};
use crate::window_state::{self, Offsets, Rect, STYLE_REMOVE, WindowState};

/// WM_APP + 5: the pipe thread queued a request. The loop drains the queue after every message,
/// so the window procedure does not need to do anything with it.
pub const WM_SHATTER_IPC: u32 = 0x8000 + 5;

/// One request handed from the pipe thread to the engine.
pub type IpcItem = (Request, oneshot::Sender<Response>);

const TIMER_TICK: usize = 1;
/// SetTimer granularity is ~15.6 ms anyway; asking for less only wastes wakeups.
const TICK_MS: u32 = 15;
/// Periodic timer, armed only while a clip is held: each tick queues `Event::ClipPoll`.
const TIMER_CLIP: usize = 2;
/// How often a held clip is checked against the desktop: catches a foreground change no WinEvent
/// reports, such as a NULL or a hidden foreground window.
const CLIP_POLL_MS: u32 = 250;
/// `diagnose` waits this long past `observe_ms` so the sampler has finished.
const DIAG_MARGIN_MS: u64 = 30;
/// Timeline entries kept in a `diagnose` reply so the line stays below the 1 MiB protocol limit.
const MAX_TIMELINE: usize = 2000;
/// WS_EX_TOOLWINDOW
const WS_EX_TOOLWINDOW: u32 = 0x80;
/// Largest absolute offset / `game_resolution` side in pixels; real desktops are far below this.
const MAX_COORD: i32 = 1_000_000;

// ------------------------------------------------------------------ message window

/// What the message window's procedure hands to the main loop.
enum Event {
    Window(isize),
    /// A top-level window's title changed (`EVENT_OBJECT_NAMECHANGE`).
    Renamed(isize),
    Changed(isize),
    MoveSize(isize, bool),
    Tick,
    /// `TIMER_CLIP` fired: re-check a held clip.
    ClipPoll,
}

thread_local! {
    /// Filled by `wnd_proc`, drained by `Engine::drain` after each `DispatchMessageW`.
    ///
    /// The procedure can run nested inside tray-icon's modal menu loop, so it only enqueues:
    /// the real work (foreign-window Win32 calls) happens at one known place with exclusive
    /// access to the engine, never re-entrantly from inside a menu.
    static EVENTS: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };
}

#[cfg(test)]
thread_local! {
    /// How many times `persist` wrote `state.json` (tests only).
    static SAVES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Window procedure of the message-only window; pass it to `win32::create_message_window`.
///
/// # Safety
/// Only meant to be called by Windows as a window procedure.
pub unsafe extern "system" fn wnd_proc(
    h: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let event = match msg {
        watcher::WM_SHATTER_WINDOW => Event::Window(wparam.0 as isize),
        watcher::WM_SHATTER_RENAMED => Event::Renamed(wparam.0 as isize),
        watcher::WM_SHATTER_CHANGED => Event::Changed(wparam.0 as isize),
        watcher::WM_SHATTER_MOVESIZE => Event::MoveSize(wparam.0 as isize, lparam.0 != 0),
        WM_TIMER if wparam.0 == TIMER_TICK => Event::Tick,
        WM_TIMER if wparam.0 == TIMER_CLIP => Event::ClipPoll,
        WM_TIMER => {
            win32::kill_timer(h, wparam.0);
            return LRESULT(0);
        }
        _ => return win32::def_window_proc(h, msg, wparam, lparam),
    };
    EVENTS.with_borrow_mut(|queue| queue.push(event));
    LRESULT(0)
}

// ------------------------------------------------------------------ small helpers

fn err(code: ErrorCode, msg: impl Into<String>) -> ErrorBody {
    ErrorBody::new(code, msg)
}

fn base_name(s: &str) -> &str {
    s.rsplit(['\\', '/']).next().unwrap_or(s)
}

/// Whether `list_windows` reports a window: an ignored one only when it is managed (so it can
/// be restored) or the caller asked for `include_ignored`.
fn listed(ignored: bool, managed: bool, include_ignored: bool) -> bool {
    !ignored || managed || include_ignored
}

fn warning(code: &str, data: Value) -> Warning {
    Warning {
        code: code.into(),
        data,
    }
}

fn foreground() -> HWND {
    win32::foreground_window()
}

/// Maps a failed write to the protocol error; an access denial on an elevated target is UIPI
/// (the resident runs `asInvoker`, so it cannot write to elevated windows).
fn w32(e: &Win32Error, pid: u32) -> ErrorBody {
    let Win32Error::Call { call, source } = e;
    if source.code() == windows::core::HRESULT::from_win32(5)
        && win32::is_elevated(pid) == Some(true)
    {
        return err(
            ErrorCode::AccessDenied,
            "access denied: the window belongs to an elevated process and Shattered Islands is not elevated",
        )
        .with_data(json!({ "elevated": true }));
    }
    let hresult = source.code().0;
    let code = win32_code(hresult);
    // The OS description is localized; only the code goes into the (English) message.
    let what = if code == hresult as u32 {
        format!("HRESULT {code:#010x}")
    } else {
        format!("os error {code}")
    };
    err(ErrorCode::Win32Error, format!("{call} failed ({what})")).with_data(json!({
        "call": call,
        "code": code,
        "hresult": format!("{:#010x}", hresult as u32),
    }))
}

/// `HRESULT_FROM_WIN32` wraps the code in facility 7; an HRESULT of another facility has no
/// Win32 code, so it is returned unchanged.
fn win32_code(hresult: i32) -> u32 {
    let v = hresult as u32;
    if v >> 16 == 0x8007 { v & 0xFFFF } else { v }
}

fn island_err(e: IslandError) -> ErrorBody {
    let code = match &e {
        IslandError::BadRef(_) => ErrorCode::InvalidParams,
        IslandError::IslandNotFound(_) => ErrorCode::IslandNotFound,
        IslandError::MonitorUnavailable(_) => ErrorCode::MonitorUnavailable,
    };
    err(code, e.to_string())
}

fn profile_err(e: ProfileError) -> ErrorBody {
    let code = match &e {
        ProfileError::UnsupportedVersion(_) => ErrorCode::UnsupportedVersion,
        ProfileError::RevisionConflict => ErrorCode::RevisionConflict,
        _ => ErrorCode::ProfileError,
    };
    err(code, e.to_string())
}

/// `island_ref` as the ids of the layout and island it resolves to, so engine output and
/// `state.json` use canonical refs; a ref that does not resolve is kept as given.
fn canonical_island(layouts: &[Layout], island_ref: Option<String>) -> Option<String> {
    island_ref.map(|r| islands::canonical_ref(layouts, &r).unwrap_or(r))
}

fn window_not_found(raw: isize) -> ErrorBody {
    err(
        ErrorCode::WindowNotFound,
        format!("window {raw} does not exist"),
    )
}

fn empty_profiles() -> ProfileFile {
    ProfileFile {
        version: profiles::SUPPORTED_VERSION,
        layouts: vec![],
        profiles: vec![],
        ignore: vec![],
        extra: Default::default(),
    }
}

/// Warnings for the settled state of a placed window: forced size, forced position, frame back.
fn outcome_warnings(
    target: Rect,
    fin: Rect,
    frame_back: bool,
    after_ms: Option<u64>,
) -> Vec<Warning> {
    let mut out = Vec::new();
    if fin.width() != target.width() || fin.height() != target.height() {
        out.push(warning(
            "size_forced",
            json!({ "w": fin.width(), "h": fin.height(), "after_ms": after_ms }),
        ));
    } else if fin != target {
        out.push(warning(
            "position_forced",
            json!({ "x": fin.left, "y": fin.top, "after_ms": after_ms }),
        ));
    }
    if frame_back {
        out.push(warning("style_reverted", json!({ "after_ms": after_ms })));
    }
    out
}

/// Our writes (state of the window right after each) merged with the changes the sampler saw.
fn build_timeline(marks: &[WriteMark], samples: &[Sample]) -> Vec<TimelineEntry> {
    let entry = |t_ms: f64, source, op: Option<String>, s: Option<&Sample>| TimelineEntry {
        t_ms,
        source,
        op,
        style: ipc::hex(s.map_or(0, |s| s.style)),
        exstyle: ipc::hex(s.map_or(0, |s| s.exstyle)),
        rect: s.map_or_else(Rect::default, |s| s.rect),
    };
    let mut out: Vec<TimelineEntry> = marks
        .iter()
        .map(|m| {
            let after = samples.iter().find(|s| s.t_ms >= m.t_ms).or(samples.last());
            entry(m.t_ms, TimelineSource::Us, Some(m.op.clone()), after)
        })
        .collect();
    let mut prev: Option<&Sample> = None;
    for s in samples {
        if prev.is_none_or(|p| (p.style, p.exstyle, p.rect) != (s.style, s.exstyle, s.rect)) {
            out.push(entry(s.t_ms, TimelineSource::Window, None, Some(s)));
        }
        prev = Some(s);
    }
    out.sort_by(|a, b| a.t_ms.total_cmp(&b.t_ms));
    out.truncate(MAX_TIMELINE);
    out
}

/// Reads the window against its target.
fn observe(h: HWND, target: Rect) -> Option<Observation> {
    let (style, exstyle) = win32::get_styles(h).ok()?;
    let rect = win32::window_rect(h).ok()?;
    let frame_back = window_state::borderless_styles(style, exstyle) != (style, exstyle);
    Some(if rect == target && !frame_back {
        Observation::AtTarget
    } else {
        Observation::Deviated { rect, frame_back }
    })
}

/// Timestamps of our own writes for `diagnose`, taken after each call returns.
struct Marks {
    t0: Instant,
    list: Vec<WriteMark>,
}

impl Marks {
    fn mark(&mut self, op: &str) {
        self.list.push(WriteMark {
            t_ms: self.t0.elapsed().as_secs_f64() * 1000.0,
            op: op.into(),
        });
    }
}

/// Writes the style only if `borderless_styles` changes it and the rect only if it differs; a
/// style change still needs `SetWindowPos` (FRAMECHANGED) so the frame is actually dropped.
fn write_geometry(
    h: HWND,
    target: Rect,
    pid: u32,
    mut marks: Option<&mut Marks>,
) -> Result<(), ErrorBody> {
    let (style, exstyle) = win32::get_styles(h).map_err(|e| w32(&e, pid))?;
    let (new_style, new_ex) = window_state::borderless_styles(style, exstyle);
    let styles_changed = (new_style, new_ex) != (style, exstyle);
    if styles_changed {
        win32::set_styles(h, new_style, new_ex).map_err(|e| w32(&e, pid))?;
        if let Some(m) = marks.as_deref_mut() {
            m.mark("set_styles");
        }
    }
    if styles_changed || win32::window_rect(h).map_err(|e| w32(&e, pid))? != target {
        win32::set_pos(h, target, win32::SWP_APPLY).map_err(|e| w32(&e, pid))?;
        if let Some(m) = marks {
            m.mark("set_pos");
        }
    }
    Ok(())
}

/// Auto-apply only: popups without a title (menus, tooltips) must not be resized now that the
/// guard no longer requires frame bits. Windows with a frame, or a title and no tool-window
/// style, qualify.
fn auto_candidate_style(style: u32, exstyle: u32, has_title: bool) -> bool {
    style & STYLE_REMOVE != 0 || (exstyle & WS_EX_TOOLWINDOW == 0 && has_title)
}

fn auto_candidate(h: HWND) -> bool {
    win32::get_styles(h).is_ok_and(|(style, exstyle)| {
        auto_candidate_style(style, exstyle, !win32::window_title(h).is_empty())
    })
}

/// The profile the automatic path applies to an unmanaged window of `name` titled `title`: the
/// best match, if enabled. After a rename only a title-rule match counts, so process-only
/// profiles behave as on show (see [`rename_worth_matching`] for the cheap checks first).
fn auto_profile<'a>(
    profiles: &'a [Profile],
    name: &str,
    title: &str,
    renamed: bool,
) -> Option<&'a Profile> {
    profiles::find(profiles, name, title)
        .filter(|p| p.enabled && (!renamed || p.title.is_some() || p.title_regex.is_some()))
}

/// Whether a title change of an unmanaged window is worth matching: some profile has a title
/// rule (otherwise the result cannot change), and the window's automatic apply has not already
/// failed (a game that shows its frame rate in the title would retry it on every frame).
fn rename_worth_matching(profiles: &[Profile], failed_before: bool) -> bool {
    !failed_before
        && profiles
            .iter()
            .any(|p| p.title.is_some() || p.title_regex.is_some())
}

/// The profile tray "Apply: `process`" uses for a window of `name` titled `title`: its best
/// match, if that is an enabled profile of `process` (a disabled winner excludes the window).
fn tray_profile<'a>(
    profiles: &'a [Profile],
    name: &str,
    title: &str,
    process: &str,
) -> Option<&'a Profile> {
    profiles::find(profiles, name, title)
        .filter(|p| p.enabled && base_name(&p.process).eq_ignore_ascii_case(base_name(process)))
}

/// The automatic path's plan for a window that matched `p`.
fn auto_plan(p: &Profile) -> Result<Plan, ErrorBody> {
    build_plan(
        Some(p),
        PlanReq {
            island: None,
            monitor: None,
            offsets: None,
            delay_ms: None,
            use_profile: true,
            game_resolution: None,
        },
    )
}

/// Saves `stored`. A state file `readopt` could not read (`unreadable`) is first moved to
/// `<file>.bad`, replacing an older bad copy, so its restore data is never overwritten; while
/// that move fails nothing is written.
fn save_state(
    store: &StateStore,
    unreadable: &mut Option<PathBuf>,
    stored: &Stored,
) -> Result<(), String> {
    if let Some(path) = unreadable.as_deref() {
        match std::fs::rename(path, path.with_extension("json.bad")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "the unreadable {} could not be moved aside, so it is not overwritten: {}",
                    path.display(),
                    crate::io_text(&e)
                ));
            }
            _ => *unreadable = None,
        }
    }
    store.save(stored).map_err(|e| e.to_string())
}

/// Frees the cursor, but only while it is still confined to `held`, the rect we set: a clip
/// another program set since is not ours to undo.
fn release_clip(held: Rect) -> win32::Result<()> {
    if win32::get_clip_cursor()? == held {
        win32::clip_cursor(None)?;
    }
    Ok(())
}

/// The `cursor_clipped` record of a state file `Stored` could not parse: the one field worth
/// acting on, since a clip left on is not harmless like a window nobody re-adopts. `None` when
/// the file cannot be read, is not JSON, or has no well-formed record.
fn salvage_clip(path: &Path) -> Option<Rect> {
    let mut file: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    serde_json::from_value(file.get_mut("cursor_clipped")?.take()).ok()
}

/// A panic unwinds through here: the cursor must not stay confined. The record stays on disk
/// for the next start.
impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(held) = self.clip_held {
            let _ = release_clip(held);
        }
    }
}

// ------------------------------------------------------------------ state

/// Pending IPC reply plus what `apply` has to report when the guard settles.
struct Reply {
    id: Id,
    tx: oneshot::Sender<Response>,
}

impl Reply {
    fn send<T: Serialize>(self, r: Result<T, ErrorBody>) {
        let resp = match r.and_then(|v| {
            serde_json::to_value(v).map_err(|e| err(ErrorCode::Internal, e.to_string()))
        }) {
            Ok(v) => Response::ok(self.id, v),
            Err(e) => Response::err(self.id, e),
        };
        let _ = self.tx.send(resp);
    }

    fn fail(self, e: ErrorBody) {
        let _ = self.tx.send(Response::err(self.id, e));
    }
}

/// An `apply` waiting for the guard to settle (or give up).
struct Pending {
    reply: Option<Reply>,
    /// When settling started (ms since engine start).
    started: u64,
    /// First deviation seen while settling.
    first_dev: Option<u64>,
    /// The frame came back at some point of the settle window, even if re-asserted since.
    frame_back_seen: bool,
    deadline: u64,
    /// Set when the guard gave up while a reply waits: the answer is due then, one settle window
    /// later, so a game that forces its size a few ms after the give-up is still reported.
    answer_at: Option<u64>,
    warnings: Vec<Warning>,
}

/// Original state of a managed window plus the rect it is forced to, fixed at capture time.
struct Managed {
    state: WindowState,
    pid: u32,
    process: String,
    target: Rect,
    /// Canonical `"layout/island"` it was placed in.
    island: Option<String>,
    /// `None` for windows re-adopted from disk and for `diagnose --keep`: restorable, not guarded.
    guard: Option<Guard>,
    watching: bool,
    /// Style pass still waiting for `delay_ms`.
    delayed_until: Option<u64>,
    /// Guard cycle in progress: the tick polls the window and asks the guard for its next step.
    settling: bool,
    reassert_due: Option<u64>,
    /// The user is dragging or resizing the window (no re-assert meanwhile).
    moving: bool,
    pending: Option<Pending>,
    forced: Option<Rect>,
    /// We made the window topmost (profile `topmost`); restore takes it out of the band again.
    made_topmost: bool,
    /// The profile asks for the mouse lock (`clip_cursor`): the cursor is confined to the client
    /// area while this is the foreground window and its placement is done.
    clip_cursor: bool,
}

/// What the plan builder decided for one window (request fields over profile fields).
#[derive(Default, Debug, PartialEq)]
struct Plan {
    island: Option<String>,
    monitor: Option<MonitorSel>,
    /// A profile's v0.1 monitor index that no longer exists falls back to the current monitor.
    lenient: bool,
    offsets: Offsets,
    game_resolution: Option<Size>,
    delay_ms: u64,
    /// The profile asks for always on top (profiles only; requests cannot set it).
    topmost: bool,
    /// The profile asks to confine the mouse to the window (profiles only, like `topmost`).
    clip_cursor: bool,
}

struct PlanReq {
    island: Option<String>,
    monitor: Option<MonitorSel>,
    offsets: Option<Offsets>,
    delay_ms: Option<u64>,
    use_profile: bool,
    game_resolution: Option<Size>,
}

enum Outcome {
    Done(ApplyResult),
    /// The reply (if any) was stored and is answered when the guard settles.
    Started,
}

fn offsets_in_range(o: &Offsets) -> bool {
    [o.left, o.top, o.right, o.bottom]
        .iter()
        .all(|v| (-MAX_COORD..=MAX_COORD).contains(v))
}

/// Request fields override fields of `prof` (the window's profile, already chosen by the caller);
/// a profile's `island` overrides its monitor/offsets. Pure.
fn build_plan(prof: Option<&Profile>, req: PlanReq) -> Result<Plan, ErrorBody> {
    if req.delay_ms.is_some_and(|d| d > MAX_DELAY_MS) {
        return Err(err(
            ErrorCode::InvalidParams,
            format!("delay_ms out of range (max {MAX_DELAY_MS})"),
        ));
    }
    if req.offsets.as_ref().is_some_and(|o| !offsets_in_range(o)) {
        return Err(err(
            ErrorCode::InvalidParams,
            format!("offsets out of range (±{MAX_COORD})"),
        ));
    }
    let prof = prof.filter(|_| req.use_profile);
    if let Some(p) = prof
        && !offsets_in_range(&p.offsets)
    {
        return Err(err(
            ErrorCode::ProfileError,
            format!("offsets out of range in the profile for {}", p.process),
        ));
    }
    let (p_island, p_monitor, p_offsets) = match prof {
        Some(p) => match &p.island {
            Some(i) => (Some(i.clone()), None, Offsets::default()),
            None => (None, p.monitor.index().map(MonitorSel::Index), p.offsets),
        },
        None => (None, None, Offsets::default()),
    };
    let mut plan = Plan {
        delay_ms: req
            .delay_ms
            .or(prof.map(|p| p.delay_ms.min(MAX_DELAY_MS)))
            .unwrap_or(0),
        game_resolution: req.game_resolution.or(prof.and_then(|p| p.game_resolution)),
        topmost: prof.is_some_and(|p| p.topmost),
        clip_cursor: prof.is_some_and(|p| p.clip_cursor),
        ..Plan::default()
    };
    if let Some(i) = req.island {
        plan.island = Some(i);
    } else if req.monitor.is_some() || req.offsets.is_some() {
        match req.monitor {
            Some(m) => plan.monitor = Some(m),
            None => {
                plan.monitor = p_monitor;
                plan.lenient = true;
            }
        }
        plan.offsets = req.offsets.unwrap_or(p_offsets);
    } else {
        plan.island = p_island;
        plan.monitor = p_monitor;
        plan.lenient = true;
        plan.offsets = p_offsets;
    }
    Ok(plan)
}

/// A `diagnose` measuring: sampler running, reply owed at `deadline`.
struct Diag {
    raw: isize,
    process: String,
    target: Rect,
    deadline: u64,
    sampler: Sampler,
    marks: Marks,
    keep: bool,
    reply: Reply,
}

pub struct Engine {
    msg_hwnd: HWND,
    ipc_rx: mpsc::Receiver<IpcItem>,
    t0: Instant,
    profiles: ProfileFile,
    profiles_path: Option<PathBuf>,
    profiles_revision: String,
    store: Option<StateStore>,
    state_unreadable: Option<PathBuf>,
    managed: HashMap<isize, Managed>,
    diags: Vec<Diag>,
    /// Windows the user restored; automatic handling skips them until an explicit apply.
    user_restored: HashSet<isize>,
    /// Windows whose automatic apply failed: their title changes are not retried.
    auto_failed: HashSet<isize>,
    /// Last foreground window that is not ours: the tray menu steals the foreground while open.
    last_foreground: isize,
    /// The rect we confined the cursor to, while we hold a clip (persisted as `cursor_clipped`).
    clip_held: Option<Rect>,
    /// The rect last asked of `ClipCursor`, while `clip_held` is set: unlike `clip_held` (what
    /// Windows kept) it matches `clip_wanted` even when the metric and Windows trim differently,
    /// so the poll compares with this.
    clip_asked: Option<Rect>,
    tick_armed: bool,
    clip_poll_armed: bool,
    status: Option<String>,
    menu_dirty: bool,
}

impl Engine {
    /// `msg_hwnd` owns the tick timer; `ipc_rx` is fed by the pipe handler.
    pub fn new(msg_hwnd: HWND, ipc_rx: mpsc::Receiver<IpcItem>) -> Self {
        let mut status = None;
        let profiles_path = match profiles::default_path() {
            Ok(p) => Some(p),
            Err(e) => {
                status = Some(format!("profiles: {e}"));
                None
            }
        };
        let (profiles, profiles_revision) = match profiles_path.as_deref().map(profiles::load) {
            Some(Ok(loaded)) => loaded,
            Some(Err(e)) => {
                eprintln!("profiles: {e}");
                status = Some(format!("profiles: {e}"));
                (empty_profiles(), String::new())
            }
            None => (empty_profiles(), String::new()),
        };
        let store = match StateStore::default_path() {
            Ok(p) => Some(StateStore::open(p)),
            Err(e) => {
                status.get_or_insert_with(|| format!("state: {e}"));
                None
            }
        };
        Self {
            msg_hwnd,
            ipc_rx,
            t0: Instant::now(),
            profiles,
            profiles_path,
            profiles_revision,
            store,
            state_unreadable: None,
            managed: HashMap::new(),
            diags: Vec::new(),
            user_restored: HashSet::new(),
            auto_failed: HashSet::new(),
            last_foreground: 0,
            clip_held: None,
            clip_asked: None,
            tick_armed: false,
            clip_poll_armed: false,
            status,
            menu_dirty: false,
        }
    }

    pub fn profiles(&self) -> &ProfileFile {
        &self.profiles
    }

    /// Presets plus the user's layouts, as shown in the tray submenu.
    pub fn layouts(&self) -> Vec<Layout> {
        islands::merged_layouts(&self.profiles.layouts)
    }

    /// Latest message for the tray tooltip, once.
    pub fn take_status(&mut self) -> Option<String> {
        self.status.take()
    }

    /// True once after the profiles changed, so the tray rebuilds its menu.
    pub fn take_menu_dirty(&mut self) -> bool {
        std::mem::take(&mut self.menu_dirty)
    }

    fn now(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    fn note(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        eprintln!("{msg}");
        self.status = Some(msg);
    }

    // -------------------------------------------------------------- lifecycle

    /// Re-adopts windows recorded by a previous run, then applies profiles to open windows.
    pub fn startup(&mut self) {
        self.readopt();
        let fg = foreground();
        if !fg.0.is_null() && win32::window_pid(fg) != std::process::id() {
            self.last_foreground = win32::hwnd_to_isize(fg);
        }
        for h in watcher::initial_scan() {
            self.on_window(h, false);
        }
    }

    /// Entries whose hwnd still exists with the same pid become managed again; the rest are dropped.
    fn readopt(&mut self) {
        let Some(store) = &self.store else { return };
        let stored = match store.load() {
            Ok(s) => s,
            // Nothing is re-adopted, and the file is kept: the next save moves it aside first. Only
            // the clip it records is acted on, and only while it is still in force.
            Err(e) => {
                let path = store.path().to_path_buf();
                self.note(format!("state: {e}"));
                if let Some(held) = salvage_clip(&path) {
                    self.release_left_clip(held);
                }
                self.state_unreadable = Some(path);
                return;
            }
        };
        // A resident that died while the mouse was locked left its clip on: free it before
        // anything else (if it is still ours).
        if let Some(held) = stored.cursor_clipped {
            self.release_left_clip(held);
        }
        let now = self.now();
        let layouts = self.layouts();
        for e in stored.entries {
            let h = win32::hwnd_from_isize(e.hwnd);
            if !win32::is_window(h) || win32::window_pid(h) != e.pid {
                continue;
            }
            let raw = e.hwnd;
            // Files from before the target was stored: restorable, but nothing to guard.
            let guarded = e.target.is_some();
            let target = e
                .target
                .unwrap_or_else(|| win32::window_rect(h).unwrap_or(e.state.rect));
            self.managed.insert(
                raw,
                Managed {
                    state: e.state,
                    pid: e.pid,
                    process: e.process,
                    target,
                    island: canonical_island(&layouts, e.island),
                    guard: None,
                    watching: false,
                    delayed_until: None,
                    settling: false,
                    reassert_due: None,
                    moving: false,
                    pending: None,
                    forced: None,
                    made_topmost: e.made_topmost,
                    clip_cursor: false,
                },
            );
            if guarded {
                self.begin_settle(raw, now);
            }
        }
        self.persist();
        self.sync_clip();
    }

    /// Frees the clip a previous run left (`held`, from its record) while it is still ours. A
    /// failure keeps the record: the next `persist` writes it back and `sync_clip` retries.
    fn release_left_clip(&mut self, held: Rect) {
        self.clip_held = Some(held);
        self.clip_asked = Some(held);
        match release_clip(held) {
            Ok(()) => {
                self.clip_held = None;
                self.clip_asked = None;
            }
            Err(e) => self.note(format!(
                "mouse lock: could not release the clip a previous run left: {e}"
            )),
        }
    }

    /// Restores everything; called after the message loop ends.
    pub fn shutdown(&mut self) {
        self.diags.clear();
        self.restore_everything();
        self.sync_clip();
        self.sync_timer();
    }

    /// Saves the managed set and the held clip; `false` when nothing was saved.
    fn persist(&mut self) -> bool {
        let Some(store) = &self.store else {
            return false;
        };
        let entries: Vec<StoredEntry> = self
            .managed
            .iter()
            .map(|(&hwnd, m)| StoredEntry {
                hwnd,
                pid: m.pid,
                process: m.process.clone(),
                state: m.state,
                target: Some(m.target),
                island: m.island.clone(),
                made_topmost: m.made_topmost,
            })
            .collect();
        let stored = Stored {
            entries,
            cursor_clipped: self.clip_held,
        };
        match save_state(store, &mut self.state_unreadable, &stored) {
            Ok(()) => {
                #[cfg(test)]
                SAVES.with(|s| s.set(s.get() + 1));
                true
            }
            Err(e) => {
                self.note(format!("state: {e}"));
                false
            }
        }
    }

    /// Drops managed windows that closed (or whose hwnd was reused by another process).
    fn prune(&mut self) {
        let dead: Vec<isize> = self
            .managed
            .iter()
            .filter(|&(&raw, m)| {
                let h = win32::hwnd_from_isize(raw);
                !win32::is_window(h) || win32::window_pid(h) != m.pid
            })
            .map(|(&raw, _)| raw)
            .collect();
        if dead.is_empty() {
            return;
        }
        for raw in dead {
            if let Some(m) = self.managed.remove(&raw) {
                watcher::unwatch(win32::hwnd_from_isize(raw));
                if let Some(Pending { reply: Some(r), .. }) = m.pending {
                    r.fail(err(
                        ErrorCode::WindowGone,
                        "the window closed during the operation",
                    ));
                }
            }
        }
        self.sync_clip();
        self.persist();
    }

    // -------------------------------------------------------------- tray API

    /// Tray "Apply": same matching as the automatic path (exclusions, path-style names, title
    /// rules), but ignores `enabled` and any earlier manual restore. Applies to the windows whose
    /// best match is a profile of `process`.
    pub fn apply_process(&mut self, process: &str) {
        for h in watcher::initial_scan() {
            let Ok(name) = win32::process_name_of(h) else {
                continue;
            };
            let Some(p) = tray_profile(
                &self.profiles.profiles,
                &name,
                &win32::window_title(h),
                process,
            ) else {
                continue;
            };
            let plan = auto_plan(p);
            self.user_restored.remove(&win32::hwnd_to_isize(h));
            self.apply_auto(h, plan);
        }
    }

    /// Tray "Place active window on island".
    pub fn place_foreground(&mut self, island_ref: &str) {
        let fg = foreground();
        let h = if fg.0.is_null() || win32::window_pid(fg) == std::process::id() {
            win32::hwnd_from_isize(self.last_foreground)
        } else {
            fg
        };
        if !win32::is_window(h) {
            self.note("there is no active window to place");
            return;
        }
        self.user_restored.remove(&win32::hwnd_to_isize(h));
        let plan = Plan {
            island: Some(island_ref.to_string()),
            ..Plan::default()
        };
        match self.apply_window(h, &plan, &mut None) {
            Ok(Outcome::Done(r)) if !r.applied => {
                let reason = r.reason.unwrap_or_default();
                self.note(format!("the window was not placed: {reason}"));
            }
            Err(e) => self.note(e.message),
            _ => {}
        }
    }

    /// Tray "Restore all".
    pub fn restore_all_user(&mut self) {
        self.restore_everything();
    }

    /// Tray "Reload profiles". A broken file keeps the profiles already in memory.
    pub fn reload(&mut self) {
        let Some(path) = self.profiles_path.clone() else {
            self.note("profiles: the APPDATA variable is not set");
            return;
        };
        match profiles::load(&path) {
            Ok((file, rev)) => {
                self.profiles = file;
                self.profiles_revision = rev;
                self.menu_dirty = true;
                self.note("profiles reloaded");
            }
            Err(e) => self.note(format!("profiles: {e}")),
        }
    }

    // -------------------------------------------------------------- events

    /// Processes queued window events, IPC requests and the tick; call after every message.
    pub fn drain(&mut self) {
        for event in EVENTS.with_borrow_mut(std::mem::take) {
            match event {
                Event::Window(raw) => {
                    self.on_window(win32::hwnd_from_isize(raw), false);
                    // Every foreground change arrives here, whatever window it is.
                    self.sync_clip();
                }
                Event::Renamed(raw) => self.on_window(win32::hwnd_from_isize(raw), true),
                Event::Changed(raw) => self.on_changed(raw),
                Event::MoveSize(raw, start) => {
                    if let Some(m) = self.managed.get_mut(&raw) {
                        m.moving = start;
                    }
                    // A re-assert deferred while the user was dragging resumes here.
                    if !start {
                        self.on_changed(raw);
                        self.sync_clip();
                    }
                }
                Event::Tick => self.tick(),
                Event::ClipPoll => {
                    if self.clip_wanted() != self.clip_asked {
                        self.sync_clip();
                    }
                }
            }
        }
        while let Ok((req, tx)) = self.ipc_rx.try_recv() {
            self.handle_ipc(req, tx);
        }
        self.sync_timer();
    }

    /// Show/foreground (`renamed` false) or title change (`renamed` true) of a top-level window:
    /// applies its profile (see [`auto_profile`]), skipping managed and user-restored windows. A
    /// managed window keeps its profile whatever its title becomes. A window whose automatic
    /// apply failed is retried on its next show or foreground, never on a rename.
    fn on_window(&mut self, h: HWND, renamed: bool) {
        if !win32::is_window(h) {
            return;
        }
        if foreground() == h && win32::window_pid(h) != std::process::id() {
            self.last_foreground = win32::hwnd_to_isize(h);
        }
        let raw = win32::hwnd_to_isize(h);
        if self.managed.contains_key(&raw) {
            return;
        }
        if !self.user_restored.is_empty() {
            self.user_restored
                .retain(|&r| win32::is_window(win32::hwnd_from_isize(r)));
            if self.user_restored.contains(&raw) {
                return;
            }
        }
        if !self.auto_failed.is_empty() {
            self.auto_failed
                .retain(|&r| win32::is_window(win32::hwnd_from_isize(r)));
        }
        if renamed {
            // Before `process_name_of`: renames of any window arrive here.
            if !rename_worth_matching(&self.profiles.profiles, self.auto_failed.contains(&raw)) {
                return;
            }
        } else {
            self.auto_failed.remove(&raw);
        }
        let Ok(name) = win32::process_name_of(h) else {
            return;
        };
        let Some(p) = auto_profile(
            &self.profiles.profiles,
            &name,
            &win32::window_title(h),
            renamed,
        ) else {
            return;
        };
        // Defence in depth: apply_window refuses ignored windows too, but returning here also
        // keeps a failed plan or Win32 read of an ignored window out of the tray's failure note
        // (remember_auto_failure).
        if profiles::is_ignored(&self.profiles.ignore, &name, &win32::window_class(h)) {
            return;
        }
        let plan = auto_plan(p);
        if auto_candidate(h) {
            self.apply_auto(h, plan);
        }
    }

    /// Applies `plan` (from the profile the caller matched) with no reply to send; failures are
    /// remembered through [`Self::remember_auto_failure`].
    fn apply_auto(&mut self, h: HWND, plan: Result<Plan, ErrorBody>) {
        let res = plan.and_then(|plan| self.apply_window(h, &plan, &mut None));
        if let Err(e) = res {
            self.remember_auto_failure(win32::hwnd_to_isize(h), &e);
        }
    }

    /// A failed automatic apply or delayed style pass of `raw`: noted in the tray status and
    /// remembered in `auto_failed`, so its title changes do not retry it, unless it only met
    /// another operation in progress (`Busy`).
    fn remember_auto_failure(&mut self, raw: isize, e: &ErrorBody) {
        if e.code != ErrorCode::Busy {
            self.auto_failed.insert(raw);
            self.note(e.message.clone());
        }
    }

    /// LOCATIONCHANGE/STATECHANGE of a managed window: a deviation starts (or continues) the
    /// guard's re-assert loop. Events that find the window at its target are our own writes.
    fn on_changed(&mut self, raw: isize) {
        let now = self.now();
        let Some(m) = self.managed.get(&raw) else {
            return;
        };
        let Some(g) = &m.guard else { return };
        if m.moving || m.reassert_due.is_some() || g.fights_back() {
            return;
        }
        let h = win32::hwnd_from_isize(raw);
        if !win32::is_window(h) {
            self.prune();
            return;
        }
        if win32::is_iconic(h) {
            return;
        }
        if let Some(obs @ Observation::Deviated { .. }) = observe(h, m.target) {
            self.feed(raw, now, obs);
        }
    }

    // -------------------------------------------------------------- guard loop

    fn feed(&mut self, raw: isize, now: u64, obs: Observation) {
        let Some(m) = self.managed.get_mut(&raw) else {
            return;
        };
        let Some(g) = m.guard.as_mut() else { return };
        let act = g.on_observation(now, obs);
        if let Observation::Deviated { frame_back, .. } = obs
            && let Some(p) = m.pending.as_mut()
        {
            p.first_dev.get_or_insert(now);
            p.frame_back_seen |= frame_back;
        }
        self.handle_action(raw, act, now);
    }

    fn handle_action(&mut self, raw: isize, act: Action, now: u64) {
        match act {
            Action::None => {}
            Action::ReassertAt(at) if at <= now => self.perform_reassert(raw, now),
            Action::ReassertAt(at) => {
                if let Some(m) = self.managed.get_mut(&raw) {
                    m.reassert_due = Some(at);
                    m.settling = true;
                }
            }
            Action::GiveUp { forced } => {
                let Some(m) = self.managed.get_mut(&raw) else {
                    return;
                };
                m.forced = forced;
                m.settling = false;
                m.reassert_due = None;
                let deferred = match m.pending.as_mut() {
                    Some(p) if p.reply.is_some() => {
                        p.answer_at = Some(now.saturating_add(GuardConfig::default().settle_ms));
                        true
                    }
                    _ => false,
                };
                let msg = match forced {
                    Some(f) => format!(
                        "{}: the game fights back and forces {}x{}",
                        m.process,
                        f.width(),
                        f.height()
                    ),
                    None => format!("{}: the game fights back and restores its frame", m.process),
                };
                self.note(msg);
                // A reply waits one settle window past the give-up (the tick answers it): the
                // game may still force its size a few ms later.
                if !deferred {
                    self.complete_pending(raw, false);
                }
            }
            Action::Settled => {
                if let Some(m) = self.managed.get_mut(&raw) {
                    m.settling = false;
                }
                self.complete_pending(raw, true);
            }
        }
    }

    /// Writes the target again if the window is still off it; otherwise tells the guard it conformed.
    fn perform_reassert(&mut self, raw: isize, now: u64) {
        let Some(m) = self.managed.get_mut(&raw) else {
            return;
        };
        let h = win32::hwnd_from_isize(raw);
        if m.moving || win32::is_iconic(h) {
            // No re-arming here (that spun the tick): the restore / MOVESIZEEND event resumes
            // the guard through `on_changed`, which finds its planned re-assert still pending.
            m.reassert_due = None;
            m.settling = false;
            return;
        }
        let (target, pid) = (m.target, m.pid);
        let obs = observe(h, target);
        if let Some(Observation::Deviated { frame_back, .. }) = obs
            && let Some(p) = m.pending.as_mut()
        {
            p.first_dev.get_or_insert(now);
            p.frame_back_seen |= frame_back;
        }
        // The game may have forced its size since the deviation that planned this re-assert:
        // tell the guard, or a give-up would report a frame-only fight (data only).
        if let Some(Observation::Deviated { rect, .. }) = obs
            && let Some(g) = m.guard.as_mut()
        {
            g.note_deviation(rect);
        }
        match obs {
            None => self.prune(),
            Some(Observation::AtTarget) => {
                let Some(m) = self.managed.get_mut(&raw) else {
                    return;
                };
                m.reassert_due = None;
                let act = m.guard.as_mut().map_or(Action::None, |g| {
                    g.on_observation(now, Observation::AtTarget)
                });
                self.handle_action(raw, act, now);
            }
            Some(Observation::Deviated { .. }) => match write_geometry(h, target, pid, None) {
                Ok(()) => {
                    if let Some(m) = self.managed.get_mut(&raw) {
                        if let Some(g) = m.guard.as_mut() {
                            g.on_reasserted(now);
                        }
                        m.reassert_due = None;
                        m.settling = true;
                    }
                    self.sync_clip();
                }
                Err(e) => {
                    if let Some(m) = self.managed.get_mut(&raw) {
                        m.guard = None;
                        m.settling = false;
                        m.reassert_due = None;
                    }
                    self.note(e.message.clone());
                    self.fail_pending(raw, e);
                }
            },
        }
    }

    /// One tick of the periodic timer: delayed style passes, guard polling, reply deadlines, diagnoses.
    fn tick(&mut self) {
        let now = self.now();
        self.tick_at(now);
    }

    fn tick_at(&mut self, now: u64) {
        let delayed: Vec<isize> = self
            .managed
            .iter()
            .filter(|(_, m)| m.delayed_until.is_some_and(|t| t <= now))
            .map(|(&raw, _)| raw)
            .collect();
        for raw in delayed {
            self.finish_delayed(raw, now);
        }
        let active: Vec<isize> = self
            .managed
            .iter()
            .filter(|(_, m)| {
                m.guard.is_some()
                    && m.delayed_until.is_none()
                    && (m.settling || m.reassert_due.is_some())
            })
            .map(|(&raw, _)| raw)
            .collect();
        for raw in active {
            self.tick_guard(raw, now);
        }
        let late: Vec<isize> = self
            .managed
            .iter()
            .filter(|(_, m)| {
                m.pending
                    .as_ref()
                    .is_some_and(|p| p.deadline <= now || p.answer_at.is_some_and(|t| t <= now))
            })
            .map(|(&raw, _)| raw)
            .collect();
        for raw in late {
            self.complete_pending(raw, false);
        }
        while let Some(i) = self.diags.iter().position(|d| d.deadline <= now) {
            self.finish_diag(i);
        }
        self.prune();
    }

    fn tick_guard(&mut self, raw: isize, now: u64) {
        // Events can miss the first fight (style changes may not raise STATECHANGE), so while a
        // cycle is open the window is also polled.
        let Some(m) = self.managed.get(&raw) else {
            return;
        };
        let h = win32::hwnd_from_isize(raw);
        if m.reassert_due.is_none()
            && !m.moving
            && !win32::is_iconic(h)
            && let Some(obs @ Observation::Deviated { .. }) = observe(h, m.target)
        {
            self.feed(raw, now, obs);
        }
        let Some(m) = self.managed.get_mut(&raw) else {
            return;
        };
        let act = m.guard.as_mut().map_or(Action::None, |g| g.on_tick(now));
        // A re-assert the guard no longer wants (the game conformed) must not block polling.
        if m.reassert_due.is_some_and(|d| d <= now) && !matches!(act, Action::ReassertAt(_)) {
            m.reassert_due = None;
        }
        self.handle_action(raw, act, now);
    }

    fn sync_timer(&mut self) {
        let need = !self.diags.is_empty()
            || self.managed.values().any(|m| {
                m.delayed_until.is_some()
                    || m.settling
                    || m.reassert_due.is_some()
                    || m.pending.is_some()
            });
        if need && !self.tick_armed {
            match win32::set_timer(self.msg_hwnd, TIMER_TICK, TICK_MS) {
                Ok(()) => self.tick_armed = true,
                Err(e) => self.note(format!("timer: {e}")),
            }
        } else if !need && self.tick_armed {
            win32::kill_timer(self.msg_hwnd, TIMER_TICK);
            self.tick_armed = false;
        }
        let poll = self.clip_held.is_some();
        if poll && !self.clip_poll_armed {
            match win32::set_timer(self.msg_hwnd, TIMER_CLIP, CLIP_POLL_MS) {
                Ok(()) => self.clip_poll_armed = true,
                Err(e) => self.note(format!("timer: {e}")),
            }
        } else if !poll && self.clip_poll_armed {
            win32::kill_timer(self.msg_hwnd, TIMER_CLIP);
            self.clip_poll_armed = false;
        }
    }

    // -------------------------------------------------------------- pending apply replies

    fn complete_pending(&mut self, raw: isize, settled: bool) {
        let Some(m) = self.managed.get_mut(&raw) else {
            return;
        };
        let Some(p) = m.pending.take() else { return };
        let h = win32::hwnd_from_isize(raw);
        let target = m.target;
        let fin = win32::window_rect(h).unwrap_or(target);
        let frame_back = p.frame_back_seen
            || win32::get_styles(h)
                .is_ok_and(|(s, e)| window_state::borderless_styles(s, e) != (s, e));
        let after_ms = p.first_dev.map(|t| t.saturating_sub(p.started));
        let mut warnings = p.warnings;
        warnings.extend(outcome_warnings(target, fin, frame_back, after_ms));
        if m.guard.as_ref().is_some_and(Guard::fights_back) {
            // The window is read now, one settle window after the give-up: a size the game
            // forced meanwhile is a forced size even if the guard only saw its frame come back.
            let data = match (fin != target).then_some(fin).or(m.forced) {
                Some(f) => json!({ "forced": { "w": f.width(), "h": f.height() } }),
                None => json!({ "style": true }),
            };
            warnings.push(warning("fights_back", data));
        }
        if let Some(reply) = p.reply {
            reply.send(Ok(ApplyResult {
                applied: true,
                reason: None,
                hwnd: raw,
                target,
                r#final: fin,
                settled,
                warnings,
            }));
        }
    }

    fn fail_pending(&mut self, raw: isize, e: ErrorBody) {
        if let Some(Pending { reply: Some(r), .. }) =
            self.managed.get_mut(&raw).and_then(|m| m.pending.take())
        {
            r.fail(e);
        }
    }

    // -------------------------------------------------------------- targets

    /// Request fields override profile fields; a profile's `island` overrides its monitor/offsets.
    fn plan_for(&self, h: HWND, req: PlanReq) -> Result<Plan, ErrorBody> {
        let name = win32::process_name_of(h).map_err(|e| w32(&e, win32::window_pid(h)))?;
        let prof = profiles::find(&self.profiles.profiles, &name, &win32::window_title(h));
        build_plan(prof, req)
    }

    fn resolve_target(&self, h: HWND, plan: &Plan) -> Result<(Rect, Vec<Warning>), ErrorBody> {
        let pid = win32::window_pid(h);
        let monitors = win32::monitors().map_err(|e| w32(&e, pid))?;
        let mut warnings = Vec::new();
        let mut rect = if let Some(r) = &plan.island {
            islands::resolve(
                &islands::merged_layouts(&self.profiles.layouts),
                r,
                &monitors,
            )
            .map_err(island_err)?
        } else {
            let current = win32::monitor_rect_of(h).map_err(|e| w32(&e, pid))?;
            let monitor = match &plan.monitor {
                None => current,
                Some(sel) => match islands::select_monitor(sel, &monitors) {
                    Ok(m) => m.rect,
                    Err(_) if plan.lenient => current,
                    Err(e) => return Err(island_err(e)),
                },
            };
            window_state::target_rect(monitor, plan.offsets)
        };
        if let Some(size) = plan.game_resolution {
            if size.width <= 0
                || size.height <= 0
                || size.width > MAX_COORD
                || size.height > MAX_COORD
            {
                return Err(err(
                    ErrorCode::InvalidParams,
                    format!("invalid game_resolution: {}x{}", size.width, size.height),
                ));
            }
            if plan.island.is_some() && rect.height() > 0 {
                let island_aspect = f64::from(rect.width()) / f64::from(rect.height());
                let game_aspect = f64::from(size.width) / f64::from(size.height);
                if (island_aspect - game_aspect).abs() / game_aspect > 0.01 {
                    warnings.push(warning(
                        "island_aspect_mismatch",
                        json!({
                            "island": { "w": rect.width(), "h": rect.height() },
                            "game": { "w": size.width, "h": size.height },
                        }),
                    ));
                }
            }
            let (centred, clipped) = islands::center_in(rect, size);
            if clipped {
                warnings.push(warning(
                    "game_resolution_exceeds_island",
                    json!({
                        "island": { "w": rect.width(), "h": rect.height() },
                        "game": { "w": size.width, "h": size.height },
                    }),
                ));
            }
            rect = centred;
        }
        Ok((rect, warnings))
    }

    // -------------------------------------------------------------- apply / restore

    /// Guard decision, capture and first write. `reply` is taken when the answer has to wait
    /// for the settle window (`Outcome::Started`).
    fn apply_window(
        &mut self,
        h: HWND,
        plan: &Plan,
        reply: &mut Option<Reply>,
    ) -> Result<Outcome, ErrorBody> {
        let raw = win32::hwnd_to_isize(h);
        if !win32::is_window(h) {
            return Err(window_not_found(raw));
        }
        let pid = win32::window_pid(h);
        let process = win32::process_name_of(h).map_err(|e| w32(&e, pid))?;
        let excluded =
            profiles::is_ignored(&self.profiles.ignore, &process, &win32::window_class(h));
        let visible = win32::is_top_level(h) && win32::is_visible(h);
        let managed = self.managed.contains_key(&raw);
        if self.diags.iter().any(|d| d.raw == raw)
            || self
                .managed
                .get(&raw)
                .is_some_and(|m| m.pending.is_some() || m.delayed_until.is_some())
        {
            return Err(err(
                ErrorCode::Busy,
                "an operation on that window is already in progress",
            ));
        }
        let (target, warnings) = if excluded || !visible {
            (Rect::default(), Vec::new())
        } else {
            self.resolve_target(h, plan)?
        };
        let (style, exstyle) = win32::get_styles(h).map_err(|e| w32(&e, pid))?;
        let rect = win32::window_rect(h).map_err(|e| w32(&e, pid))?;
        let now = self.now();
        let island = canonical_island(&self.layouts(), plan.island.clone());
        let skipped = |reason: &str, target: Rect| {
            Ok(Outcome::Done(ApplyResult {
                applied: false,
                reason: Some(reason.into()),
                hwnd: raw,
                target,
                r#final: rect,
                settled: true,
                warnings: Vec::new(),
            }))
        };
        match guard::decide(
            excluded,
            visible,
            managed,
            rect == target,
            window_state::borderless_styles(style, exstyle) != (style, exstyle),
        ) {
            Decision::Skip(SkipReason::Excluded) => return skipped("excluded", target),
            Decision::Skip(SkipReason::NotTopLevelVisible) => {
                return Err(err(
                    ErrorCode::WindowNotFound,
                    "not a visible top-level window",
                ));
            }
            Decision::AlreadyPlaced => {
                if let Some(m) = self.managed.get_mut(&raw) {
                    m.target = target;
                    m.island = island;
                    if let Some(g) = m.guard.as_mut() {
                        g.reset(target, now);
                    }
                }
                self.persist();
                return Ok(Outcome::Done(ApplyResult {
                    applied: false,
                    reason: Some("already_placed".into()),
                    hwnd: raw,
                    target,
                    r#final: rect,
                    settled: true,
                    warnings,
                }));
            }
            Decision::Capture => {}
        }
        let fresh = !managed;
        if fresh {
            self.capture(h, pid, &process, target, island)?;
        } else if let Some(m) = self.managed.get_mut(&raw) {
            m.target = target;
            m.island = island;
            self.persist();
        }
        let delayed = fresh && plan.delay_ms > 0;
        // v0.1 order for delayed apply: position now, style pass after the delay.
        let written = if delayed {
            if rect == target {
                Ok(())
            } else {
                win32::set_pos(h, target, win32::SWP_APPLY).map_err(|e| w32(&e, pid))
            }
        } else {
            write_geometry(h, target, pid, None)
        };
        if let Err(e) = written.and_then(|()| self.make_topmost(raw, plan.topmost, exstyle)) {
            if fresh {
                let _ = self.restore_window(raw);
            }
            return Err(e);
        }
        let Some(m) = self.managed.get_mut(&raw) else {
            return Err(err(ErrorCode::WindowGone, "the window disappeared"));
        };
        m.pending = Some(Pending {
            reply: reply.take(),
            started: now,
            first_dev: None,
            frame_back_seen: false,
            deadline: now
                .saturating_add(plan.delay_ms)
                .saturating_add(PENDING_GRACE_MS),
            answer_at: None,
            warnings,
        });
        if delayed {
            m.delayed_until = Some(now.saturating_add(plan.delay_ms));
        } else {
            self.begin_settle(raw, now);
        }
        self.lock_mouse(raw, plan.clip_cursor);
        Ok(Outcome::Started)
    }

    /// Records the original state (always, even if nothing needs writing) and starts managing.
    fn capture(
        &mut self,
        h: HWND,
        pid: u32,
        process: &str,
        target: Rect,
        island: Option<String>,
    ) -> Result<(), ErrorBody> {
        let mut maximized = win32::is_zoomed(h);
        if maximized || win32::is_iconic(h) {
            win32::show(h, ShowCmd::Restore);
            // IsZoomed is false while iconic, and SW_RESTORE of a window minimized from
            // maximized brings it back maximized: undo that and remember it was maximized.
            if win32::is_zoomed(h) {
                maximized = true;
                win32::show(h, ShowCmd::Restore);
            }
        }
        let read = (|| -> win32::Result<(u32, u32, Rect)> {
            let (style, exstyle) = win32::get_styles(h)?;
            Ok((style, exstyle, win32::window_rect(h)?))
        })();
        let (style, exstyle, rect) = match read {
            Ok(v) => v,
            Err(e) => {
                if maximized {
                    win32::show(h, ShowCmd::Maximize);
                }
                return Err(w32(&e, pid));
            }
        };
        let raw = win32::hwnd_to_isize(h);
        self.managed.insert(
            raw,
            Managed {
                state: WindowState {
                    hwnd: raw,
                    style,
                    exstyle,
                    rect,
                    maximized,
                },
                pid,
                process: process.to_string(),
                target,
                island,
                guard: None,
                watching: false,
                delayed_until: None,
                settling: false,
                reassert_due: None,
                moving: false,
                pending: None,
                forced: None,
                made_topmost: false,
                clip_cursor: false,
            },
        );
        self.persist();
        Ok(())
    }

    /// After the first write of a `topmost` apply (`want`): puts the managed window in the
    /// topmost band unless its `exstyle` says it already is, and records that we did.
    fn make_topmost(&mut self, raw: isize, want: bool, exstyle: u32) -> Result<(), ErrorBody> {
        let Some(m) = self.managed.get_mut(&raw) else {
            return Ok(());
        };
        if !window_state::should_set_topmost(want, exstyle) {
            return Ok(());
        }
        // Recorded before the change, so a crash mid-call still gets the window restored.
        let pid = m.pid;
        m.made_topmost = true;
        self.persist();
        if let Err(e) = win32::set_topmost(win32::hwnd_from_isize(raw), true) {
            if let Some(m) = self.managed.get_mut(&raw) {
                m.made_topmost = false;
            }
            self.persist();
            return Err(w32(&e, pid));
        }
        Ok(())
    }

    /// After the first write of an apply: records that the profile asks for the mouse lock (a
    /// later apply without it never unlocks, like `topmost`) and brings the clip up to date.
    fn lock_mouse(&mut self, raw: isize, want: bool) {
        if let Some(m) = self.managed.get_mut(&raw) {
            m.clip_cursor |= want;
        }
        self.sync_clip();
    }

    /// The rect the cursor must be confined to right now: the client area (trimmed to the virtual
    /// screen) of the foreground window when it is a managed window whose profile has `clip_cursor` and whose style pass
    /// is done. Recomputed from the desktop every time, so no event can leave it stale.
    fn clip_wanted(&self) -> Option<Rect> {
        let fg = foreground();
        let m = self.managed.get(&win32::hwnd_to_isize(fg))?;
        let client = win32::client_rect_screen(fg).ok()?;
        let screen = win32::virtual_screen();
        window_state::clip_target(m.clip_cursor, m.delayed_until.is_none(), client, screen)
    }

    /// Makes the cursor clip match [`Self::clip_wanted`]: confines it, renews the rect (the
    /// window moved or came back to the foreground) or frees the cursor. Called on every
    /// foreground change and wherever a managed window's placement or existence changes; a
    /// no-op when nothing is or was clipped.
    fn sync_clip(&mut self) {
        match (self.clip_held, self.clip_wanted()) {
            (None, None) => {}
            (held, Some(rect)) => self.clip_set(held, rect),
            (Some(held), None) => self.clip_release(held),
        }
    }

    /// Confines the cursor to `rect`, again even when it is the rect already held: Windows drops
    /// the clip on a desktop switch. The rect is on disk before the change, so a crash while the
    /// mouse is confined still gets it freed at the next start; with no record saved there is no
    /// clip.
    fn clip_set(&mut self, held: Option<Rect>, rect: Rect) {
        let changed = held != Some(rect);
        if changed {
            self.clip_held = Some(rect);
            if !self.persist() {
                self.clip_held = held;
                self.note("mouse lock: not confining the cursor, state.json cannot be saved");
                return;
            }
        }
        if let Err(e) = win32::clip_cursor(Some(rect)) {
            if changed {
                self.clip_held = held;
                self.persist();
            }
            self.note(format!("mouse lock: {e}"));
            return;
        }
        self.clip_asked = Some(rect);
        // The rect is already trimmed to the virtual screen, so this only writes when the metric
        // and Windows disagree (a display change in between): the release compares with what
        // is in force, so record that.
        if let Ok(set) = win32::get_clip_cursor()
            && set != rect
        {
            self.clip_held = Some(set);
            self.persist();
        }
    }

    /// Frees the cursor if the clip is still ours. A failure keeps the record, so the next sync
    /// (and the next start) tries again.
    fn clip_release(&mut self, held: Rect) {
        match release_clip(held) {
            Ok(()) => {
                self.clip_held = None;
                self.clip_asked = None;
                self.persist();
            }
            Err(e) => self.note(format!("mouse lock: {e}")),
        }
    }

    /// Starts a guard cycle at the current time and hooks the window for deviations.
    fn begin_settle(&mut self, raw: isize, now: u64) {
        let Some(m) = self.managed.get_mut(&raw) else {
            return;
        };
        m.guard = Some(Guard::new(GuardConfig::default(), m.target, now));
        m.settling = true;
        m.reassert_due = None;
        m.forced = None;
        if let Some(p) = m.pending.as_mut() {
            p.started = now;
            p.first_dev = None;
            p.frame_back_seen = false;
        }
        if !m.watching {
            match watcher::watch(win32::hwnd_from_isize(raw)) {
                Ok(()) => m.watching = true,
                Err(e) => {
                    let msg = format!("{}: deviations are not watched: {e}", m.process);
                    self.note(msg);
                }
            }
        }
    }

    /// Style pass of a delayed apply; the window was already positioned.
    fn finish_delayed(&mut self, raw: isize, now: u64) {
        let h = win32::hwnd_from_isize(raw);
        let Some(m) = self.managed.get_mut(&raw) else {
            return;
        };
        m.delayed_until = None;
        let (target, pid) = (m.target, m.pid);
        if !win32::is_window(h) {
            self.prune();
            return;
        }
        match write_geometry(h, target, pid, None) {
            Ok(()) => {
                self.begin_settle(raw, now);
                self.sync_clip();
            }
            Err(e) => {
                self.remember_auto_failure(raw, &e);
                self.fail_pending(raw, e);
                let _ = self.restore_window(raw);
            }
        }
    }

    /// Attempts every step even when one fails, always forgets the window and returns the first
    /// error. `None`: the window was not managed. The bool is "exact": style, ex-style and rect
    /// (or the maximized state) read back equal to the original.
    fn restore_window(&mut self, raw: isize) -> Option<(bool, Result<(), ErrorBody>)> {
        let m = self.managed.remove(&raw)?;
        let h = win32::hwnd_from_isize(raw);
        watcher::unwatch(h);
        if let Some(Pending { reply: Some(r), .. }) = m.pending {
            r.fail(err(ErrorCode::Busy, "operation cancelled by a restore"));
        }
        self.sync_clip();
        self.persist();
        if !win32::is_window(h) {
            return Some((false, Ok(())));
        }
        let orig = m.state;
        let mut first: Option<ErrorBody> = None;
        let mut note = |r: win32::Result<()>| {
            if let Err(e) = r {
                first.get_or_insert(w32(&e, m.pid));
            }
        };
        note(win32::set_styles(h, orig.style, orig.exstyle));
        if window_state::should_clear_topmost(m.made_topmost, orig.exstyle) {
            note(win32::set_topmost(h, false));
        }
        note(win32::set_pos(h, orig.rect, win32::SWP_RESTORE));
        if orig.maximized {
            win32::show(h, ShowCmd::Maximize);
        }
        let exact = win32::get_styles(h).is_ok_and(|s| s == (orig.style, orig.exstyle))
            && if orig.maximized {
                win32::is_zoomed(h)
            } else {
                win32::window_rect(h).is_ok_and(|r| r == orig.rect)
            };
        Some((exact, first.map_or(Ok(()), Err)))
    }

    /// Restores every managed window even if some fail; remembers them so they are not re-applied.
    fn restore_everything(&mut self) -> RestoreAllResult {
        self.prune();
        let raws: Vec<isize> = self.managed.keys().copied().collect();
        let mut out = RestoreAllResult {
            restored: 0,
            failed: Vec::new(),
        };
        for raw in raws {
            match self.restore_window(raw) {
                Some((_, Ok(()))) => out.restored += 1,
                Some((_, Err(e))) => {
                    eprintln!("restore {raw:#x} failed: {}", e.message);
                    out.failed.push(RestoreFailure {
                        hwnd: raw,
                        error: e.message,
                    });
                }
                None => {}
            }
            self.user_restored.insert(raw);
        }
        out
    }

    // -------------------------------------------------------------- diagnose

    fn begin_diagnose(
        &mut self,
        p: &DiagnoseParams,
        reply: &mut Option<Reply>,
    ) -> Result<(), ErrorBody> {
        let h = self.find_window(&p.window)?;
        let raw = win32::hwnd_to_isize(h);
        let pid = win32::window_pid(h);
        let process = win32::process_name_of(h).map_err(|e| w32(&e, pid))?;
        if profiles::is_ignored(&self.profiles.ignore, &process, &win32::window_class(h)) {
            return Err(err(
                ErrorCode::ExcludedProcess,
                format!("{process} is on the ignore list"),
            ));
        }
        if !(win32::is_top_level(h) && win32::is_visible(h)) {
            return Err(err(
                ErrorCode::WindowNotFound,
                "not a visible top-level window",
            ));
        }
        if self.managed.contains_key(&raw) || self.diags.iter().any(|d| d.raw == raw) {
            return Err(err(
                ErrorCode::Busy,
                "the window is already managed or being diagnosed; restore it before diagnosing",
            ));
        }
        let req = PlanReq {
            island: p.island.clone(),
            monitor: p.monitor.clone(),
            offsets: None,
            delay_ms: None,
            use_profile: true,
            game_resolution: None,
        };
        let plan = self.plan_for(h, req)?;
        let (target, _) = self.resolve_target(h, &plan)?;
        let observe_ms = p.observe_ms.clamp(100, ipc::MAX_OBSERVE_MS);
        let Some(owed) = reply.take() else {
            return Err(err(ErrorCode::Internal, "diagnose without a reply channel"));
        };
        let island = canonical_island(&self.layouts(), plan.island.clone());
        if let Err(e) = self.capture(h, pid, &process, target, island) {
            *reply = Some(owed);
            return Err(e);
        }
        // Marks and samples share one origin: the clock starts just before the sampler.
        let t0 = Instant::now();
        let sampler = diagnose::start_sampler(raw, observe_ms);
        let mut marks = Marks {
            t0,
            list: Vec::new(),
        };
        if let Err(e) = write_geometry(h, target, pid, Some(&mut marks)) {
            let _ = self.restore_window(raw);
            *reply = Some(owed);
            return Err(e);
        }
        let deadline = self.now() + observe_ms + DIAG_MARGIN_MS;
        self.diags.push(Diag {
            raw,
            process,
            target,
            deadline,
            sampler,
            marks,
            keep: p.keep,
            reply: owed,
        });
        Ok(())
    }

    fn finish_diag(&mut self, index: usize) {
        let d = self.diags.remove(index);
        let samples = d.sampler.finish();
        let h = win32::hwnd_from_isize(d.raw);
        let gone = !win32::is_window(h);
        let fin = win32::window_rect(h)
            .ok()
            .or_else(|| samples.last().map(|s| s.rect))
            .unwrap_or(d.target);
        let awareness = win32::dpi_awareness_of(h);
        let awareness_name = serde_json::to_value(awareness)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "unknown".into());
        let analysis = diagnose::analyse(
            d.target,
            &d.marks.list,
            &samples,
            &awareness_name,
            win32::monitor_dpi_at(d.target),
            &d.process,
        );
        let restored = !d.keep && !gone && matches!(self.restore_window(d.raw), Some((_, Ok(()))));
        if d.keep || gone {
            self.prune();
        }
        d.reply.send(Ok(DiagnoseResult {
            hwnd: d.raw,
            process: d.process,
            target: d.target,
            verdict: analysis.verdict,
            timeline: build_timeline(&d.marks.list, &samples),
            r#final: fin,
            forced_size: analysis.forced_size,
            revert_latency_ms: analysis.revert_latency_ms,
            dpi_awareness: awareness,
            recommendations: analysis.recommendations,
            restored,
        }));
    }

    // -------------------------------------------------------------- IPC

    fn find_window(&self, r: &WindowRef) -> Result<HWND, ErrorBody> {
        if let Some(raw) = r.hwnd {
            let h = win32::hwnd_from_isize(raw);
            return if win32::is_window(h) {
                Ok(h)
            } else {
                Err(window_not_found(raw))
            };
        }
        if r.process.is_none() && r.title.is_none() {
            return Err(err(
                ErrorCode::InvalidParams,
                "window needs hwnd, or process and/or title",
            ));
        }
        let process = r.process.as_deref().map(base_name);
        let title = r.title.as_deref().map(str::to_lowercase);
        let mut hits: Vec<(HWND, String, String)> = Vec::new();
        for h in watcher::initial_scan() {
            let name = win32::process_name_of(h).unwrap_or_default();
            if process.is_some_and(|p| !name.eq_ignore_ascii_case(p)) {
                continue;
            }
            let t = win32::window_title(h);
            if title
                .as_ref()
                .is_some_and(|q| !t.to_lowercase().contains(q))
            {
                continue;
            }
            hits.push((h, name, t));
        }
        if hits.len() > 1 && hits.iter().any(|(_, _, t)| !t.is_empty()) {
            hits.retain(|(_, _, t)| !t.is_empty());
        }
        match hits.as_slice() {
            [] => Err(err(ErrorCode::WindowNotFound, "no window matches")),
            [(h, _, _)] => Ok(*h),
            many => Err(err(
                ErrorCode::AmbiguousWindow,
                format!("{} windows match; give an hwnd or a more specific title", many.len()),
            )
            .with_data(json!({
                "candidates": many
                    .iter()
                    .map(|(h, p, t)| json!({ "hwnd": win32::hwnd_to_isize(*h), "process": p, "title": t }))
                    .collect::<Vec<_>>()
            }))),
        }
    }

    fn handle_ipc(&mut self, req: Request, tx: oneshot::Sender<Response>) {
        self.prune();
        let Request { id, method, params } = req;
        let reply = Reply { id, tx };
        match method.as_str() {
            "hello" => match ipc::parse_params::<HelloParams>(params) {
                Ok(_) => reply.send(Ok(self.hello())),
                Err(e) => reply.fail(e),
            },
            "list_windows" => {
                reply.send(ipc::parse_params(params).and_then(|p| self.list_windows(&p)))
            }
            "apply" => match ipc::parse_params::<ApplyParams>(params) {
                Ok(p) => {
                    let req = PlanReq {
                        island: p.island,
                        monitor: p.monitor,
                        offsets: p.offsets,
                        delay_ms: p.delay_ms,
                        use_profile: p.use_profile,
                        game_resolution: None,
                    };
                    self.apply_request(&p.window, req, reply);
                }
                Err(e) => reply.fail(e),
            },
            "place" => match ipc::parse_params::<PlaceParams>(params) {
                Ok(p) => {
                    let req = PlanReq {
                        island: Some(p.island),
                        monitor: None,
                        offsets: None,
                        delay_ms: None,
                        use_profile: false,
                        game_resolution: p.game_resolution,
                    };
                    self.apply_request(&p.window, req, reply);
                }
                Err(e) => reply.fail(e),
            },
            "restore" => {
                reply.send(ipc::parse_params(params).and_then(|p| self.restore_request(&p)))
            }
            "restore_all" => match ipc::parse_params::<RestoreAllParams>(params) {
                Ok(_) => reply.send(Ok(self.restore_everything())),
                Err(e) => reply.fail(e),
            },
            "list_islands" => match ipc::parse_params::<ListIslandsParams>(params) {
                Ok(_) => reply.send(self.list_islands()),
                Err(e) => reply.fail(e),
            },
            "get_profiles" => match ipc::parse_params::<GetProfilesParams>(params) {
                Ok(_) => reply.send(self.get_profiles()),
                Err(e) => reply.fail(e),
            },
            "set_profiles" => {
                reply.send(ipc::parse_params(params).and_then(|p| self.set_profiles(p)))
            }
            "diagnose" => match ipc::parse_params::<DiagnoseParams>(params) {
                Ok(p) => {
                    let mut slot = Some(reply);
                    if let Err(e) = self.begin_diagnose(&p, &mut slot)
                        && let Some(r) = slot
                    {
                        r.fail(e);
                    }
                }
                Err(e) => reply.fail(e),
            },
            other => reply.fail(err(
                ErrorCode::UnknownMethod,
                format!("unknown method: {other}"),
            )),
        }
    }

    fn hello(&self) -> HelloResult {
        HelloResult {
            protocol: ipc::PROTOCOL,
            version: env!("CARGO_PKG_VERSION").into(),
            pid: std::process::id(),
            profiles_revision: self.profiles_revision.clone(),
        }
    }

    fn apply_request(&mut self, window: &WindowRef, req: PlanReq, reply: Reply) {
        let mut slot = Some(reply);
        let res = self.find_window(window).and_then(|h| {
            let plan = self.plan_for(h, req)?;
            self.user_restored.remove(&win32::hwnd_to_isize(h));
            self.apply_window(h, &plan, &mut slot)
        });
        // `Started` has already taken the reply; everything else is answered here.
        if let Some(reply) = slot {
            match res {
                Ok(Outcome::Done(r)) => reply.send(Ok(r)),
                Ok(Outcome::Started) => reply.fail(err(ErrorCode::Internal, "reply lost")),
                Err(e) => reply.fail(e),
            }
        }
    }

    fn restore_request(&mut self, p: &RestoreParams) -> Result<RestoreResult, ErrorBody> {
        // Pruned first: a managed entry whose hwnd now belongs to another process (reused
        // handle) must never get the dead window's state; a live window is looked up as usual.
        self.prune();
        let raw = match p.window.hwnd.filter(|r| self.managed.contains_key(r)) {
            Some(r) => r,
            None => win32::hwnd_to_isize(self.find_window(&p.window)?),
        };
        match self.restore_window(raw) {
            None => Ok(RestoreResult {
                restored: false,
                exact: false,
                hwnd: raw,
            }),
            Some((exact, result)) => {
                self.user_restored.insert(raw);
                result?;
                Ok(RestoreResult {
                    restored: true,
                    exact,
                    hwnd: raw,
                })
            }
        }
    }

    fn list_windows(&self, p: &ListWindowsParams) -> Result<ListWindowsResult, ErrorBody> {
        let monitors = win32::monitors().map_err(|e| w32(&e, 0))?;
        let handles = win32::top_level_windows().map_err(|e| w32(&e, 0))?;
        let mut windows = Vec::new();
        for h in handles {
            if !win32::is_top_level(h) || (!p.include_hidden && !win32::is_visible(h)) {
                continue;
            }
            let raw = win32::hwnd_to_isize(h);
            let managed = self.managed.get(&raw);
            if p.only_managed && managed.is_none() {
                continue;
            }
            let process = win32::process_name_of(h).unwrap_or_default();
            if p.process
                .as_deref()
                .is_some_and(|f| !process.eq_ignore_ascii_case(base_name(f)))
            {
                continue;
            }
            let class = win32::window_class(h);
            let ignored = profiles::is_ignored(&self.profiles.ignore, &process, &class);
            if !listed(ignored, managed.is_some(), p.include_ignored) {
                continue;
            }
            let (Ok((style, exstyle)), Ok(rect)) = (win32::get_styles(h), win32::window_rect(h))
            else {
                continue;
            };
            let (w, hh) = win32::client_size(h).unwrap_or((0, 0));
            let monitor = win32::monitor_rect_of(h)
                .ok()
                .and_then(|r| monitors.iter().find(|m| m.rect == r));
            let pid = win32::window_pid(h);
            windows.push(WindowInfo {
                hwnd: raw,
                pid,
                process,
                title: win32::window_title(h),
                class,
                visible: win32::is_visible(h),
                style: ipc::hex(style),
                exstyle: ipc::hex(exstyle),
                rect,
                client: ClientSize { w, h: hh },
                monitor: WindowMonitor {
                    index: monitor.map_or(0, |m| m.index),
                    device: monitor.map(|m| m.device.clone()).unwrap_or_default(),
                },
                dpi: win32::dpi_of(h),
                dpi_awareness: win32::dpi_awareness_of(h),
                elevated: win32::is_elevated(pid),
                maximized: win32::is_zoomed(h),
                minimized: win32::is_iconic(h),
                managed: managed.is_some(),
                ignored,
                island: managed.and_then(|m| m.island.clone()),
            });
        }
        Ok(ListWindowsResult { windows })
    }

    /// Layouts whose monitor is not connected are left out: they cannot be resolved to rects.
    fn list_islands(&self) -> Result<ListIslandsResult, ErrorBody> {
        let monitors = win32::monitors().map_err(|e| w32(&e, 0))?;
        let mut layouts = Vec::new();
        let all = islands::merged_layouts(&self.profiles.layouts);
        for l in &all {
            let Ok(mon) = islands::select_monitor(&l.monitor, &monitors) else {
                continue;
            };
            let islands = l
                .islands
                .iter()
                .map(|i| {
                    let reference = format!("{}/{}", l.id, i.id);
                    let mut occupants: Vec<isize> = self
                        .managed
                        .iter()
                        .filter(|(_, m)| {
                            m.island
                                .as_deref()
                                .and_then(|r| islands::canonical_ref(&all, r))
                                .is_some_and(|c| c == reference)
                        })
                        .map(|(&raw, _)| raw)
                        .collect();
                    occupants.sort_unstable();
                    IslandInfo {
                        id: i.id.clone(),
                        rect: islands::island_rect_on(mon.rect, &i.rect),
                        occupants,
                    }
                })
                .collect();
            layouts.push(LayoutInfo {
                id: l.id.clone(),
                monitor: l.monitor.clone(),
                islands,
            });
        }
        Ok(ListIslandsResult { monitors, layouts })
    }

    fn profiles_path(&self) -> Result<PathBuf, ErrorBody> {
        self.profiles_path
            .clone()
            .ok_or_else(|| err(ErrorCode::ProfileError, "the APPDATA variable is not set"))
    }

    /// Reads the file from disk (so `revision` is its real hash) and adopts it.
    fn get_profiles(&mut self) -> Result<GetProfilesResult, ErrorBody> {
        let path = self.profiles_path()?;
        let (file, revision) = profiles::load(&path).map_err(profile_err)?;
        let result = GetProfilesResult {
            path: path.display().to_string(),
            revision: revision.clone(),
            version: file.version,
            profiles: file.profiles.clone(),
            layouts: file.layouts.clone(),
            ignore: file.ignore.clone(),
            warnings: profiles::validate(&file),
        };
        if revision != self.profiles_revision {
            self.menu_dirty = true;
        }
        self.profiles = file;
        self.profiles_revision = revision;
        Ok(result)
    }

    fn set_profiles(&mut self, p: SetProfilesParams) -> Result<SetProfilesResult, ErrorBody> {
        let (file, result) = Self::apply_set_profiles(&self.profiles_path()?, p)?;
        self.profiles = file;
        self.profiles_revision = result.revision.clone();
        self.menu_dirty = true;
        Ok(result)
    }

    /// The file side of `set_profiles`: load → revision check → upsert → validate → save.
    fn apply_set_profiles(
        path: &Path,
        p: SetProfilesParams,
    ) -> Result<(ProfileFile, SetProfilesResult), ErrorBody> {
        // An invalid file on disk is reported, never overwritten: the user can fix a hand edit.
        let (mut file, revision) = profiles::load(path).map_err(profile_err)?;
        if p.expected_revision
            .as_ref()
            .is_some_and(|exp| *exp != revision)
        {
            return Err(profile_err(ProfileError::RevisionConflict));
        }
        let upserted: HashSet<ProfileKey> =
            p.profiles.iter().flatten().map(ProfileKey::of).collect();
        let upserted_layouts: HashSet<String> =
            p.layouts.iter().flatten().map(|l| l.id.clone()).collect();
        let upserted_ignore: HashSet<profiles::IgnoreKey> = p
            .ignore
            .iter()
            .flatten()
            .map(profiles::IgnoreKey::of)
            .collect();
        profiles::upsert(
            &mut file,
            p.profiles.unwrap_or_default(),
            p.layouts.unwrap_or_default(),
            p.remove.unwrap_or_default(),
            p.remove_layouts,
            p.replace_extras,
        );
        profiles::upsert_ignore(
            &mut file,
            p.ignore.unwrap_or_default(),
            p.remove_ignore.unwrap_or_default(),
            p.replace_extras,
        );
        let warnings = profiles::validate(&file);
        // Invalid combinations in what this call wrote are rejected; older findings stay warnings.
        let rejected: Vec<&Warning> = warnings
            .iter()
            .filter(|w| {
                profiles::is_blocking(&w.code)
                    && match w.data.get("process").and_then(Value::as_str) {
                        Some(n) => {
                            let rule = |k: &str| w.data.get(k).and_then(Value::as_str);
                            upserted.contains(&ProfileKey::new(
                                n,
                                rule("title"),
                                rule("title_regex"),
                            ))
                        }
                        None => match w.data.get("ignore") {
                            Some(i) => {
                                let field = |k: &str| i.get(k).and_then(Value::as_str);
                                upserted_ignore.contains(&profiles::IgnoreKey::new(
                                    field("process"),
                                    field("class"),
                                ))
                            }
                            None => w
                                .data
                                .get("layout")
                                .and_then(Value::as_str)
                                .is_some_and(|l| upserted_layouts.contains(l)),
                        },
                    }
            })
            .collect();
        if !rejected.is_empty() {
            return Err(
                err(ErrorCode::ProfileError, "profiles rejected by validation")
                    .with_data(json!({ "warnings": rejected })),
            );
        }
        profiles::save_atomic(path, &file).map_err(profile_err)?;
        let bytes = std::fs::read(path).map_err(|e| profile_err(e.into()))?;
        let revision = profiles::revision(&bytes);
        Ok((file, SetProfilesResult { revision, warnings }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::MonitorChoice;

    const fn r(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn warnings_size_position_style() {
        let target = r(2560, 0, 5120, 1440);
        assert!(outcome_warnings(target, target, false, None).is_empty());
        let w = outcome_warnings(target, r(0, 0, 1280, 720), false, Some(60));
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].code, "size_forced");
        assert_eq!(w[0].data, json!({ "w": 1280, "h": 720, "after_ms": 60 }));
        let w = outcome_warnings(target, r(100, 0, 2660, 1440), true, None);
        assert_eq!(
            w.iter().map(|x| x.code.as_str()).collect::<Vec<_>>(),
            ["position_forced", "style_reverted"]
        );
    }

    #[test]
    fn timeline_dedups_samples_and_orders_marks() {
        let s = |t_ms, left| Sample {
            t_ms,
            style: 0x1000_0000,
            exstyle: 0,
            rect: r(left, 0, left + 10, 10),
        };
        let samples = [s(0.0, 0), s(1.0, 0), s(2.0, 5), s(3.0, 5), s(4.0, 0)];
        let marks = [WriteMark {
            t_ms: 0.5,
            op: "set_pos".into(),
        }];
        let t = build_timeline(&marks, &samples);
        let kinds: Vec<_> = t.iter().map(|e| (e.t_ms, e.source)).collect();
        assert_eq!(
            kinds,
            [
                (0.0, TimelineSource::Window),
                (0.5, TimelineSource::Us),
                (2.0, TimelineSource::Window),
                (4.0, TimelineSource::Window),
            ]
        );
        assert_eq!(t[1].op.as_deref(), Some("set_pos"));
        assert_eq!(t[1].style, "0x10000000");
    }

    #[test]
    fn base_name_strips_directories() {
        assert_eq!(base_name("C:\\Games\\a.exe"), "a.exe");
        assert_eq!(base_name("a.exe"), "a.exe");
    }

    fn profile(process: &str) -> Profile {
        Profile {
            process: process.into(),
            title: None,
            title_regex: None,
            enabled: true,
            monitor: MonitorChoice::Current,
            offsets: Offsets::default(),
            delay_ms: 0,
            topmost: false,
            clip_cursor: false,
            island: None,
            game_resolution: None,
            extra: Default::default(),
        }
    }

    fn file(profiles: Vec<Profile>) -> ProfileFile {
        ProfileFile {
            version: profiles::SUPPORTED_VERSION,
            layouts: vec![],
            profiles,
            ignore: vec![],
            extra: Default::default(),
        }
    }

    fn req() -> PlanReq {
        PlanReq {
            island: None,
            monitor: None,
            offsets: None,
            delay_ms: None,
            use_profile: true,
            game_resolution: None,
        }
    }

    #[test]
    fn plan_takes_topmost_from_the_profile_only() {
        let mut p = profile("a.exe");
        p.topmost = true;
        let f = file(vec![p]);
        assert!(plan_of(&f, "a.exe", "", req()).unwrap().topmost);
        let ignored = PlanReq {
            use_profile: false,
            ..req()
        };
        assert!(!plan_of(&f, "a.exe", "", ignored).unwrap().topmost);
        let plain = file(vec![profile("a.exe")]);
        assert!(!plan_of(&plain, "a.exe", "", req()).unwrap().topmost);
    }

    #[test]
    fn plan_takes_clip_cursor_from_the_profile_only() {
        let mut p = profile("a.exe");
        p.clip_cursor = true;
        let f = file(vec![p]);
        assert!(plan_of(&f, "a.exe", "", req()).unwrap().clip_cursor);
        let ignored = PlanReq {
            use_profile: false,
            ..req()
        };
        assert!(!plan_of(&f, "a.exe", "", ignored).unwrap().clip_cursor);
        let plain = file(vec![profile("a.exe")]);
        assert!(!plan_of(&plain, "a.exe", "", req()).unwrap().clip_cursor);
        assert!(
            !Plan::default().clip_cursor,
            "`place` never locks the mouse"
        );
    }

    /// What `plan_for` builds for a window of `name` titled `title`.
    fn plan_of(f: &ProfileFile, name: &str, title: &str, rq: PlanReq) -> Result<Plan, ErrorBody> {
        build_plan(profiles::find(&f.profiles, name, title), rq)
    }

    #[test]
    fn plan_without_profile_or_params_uses_current_monitor() {
        let plan = plan_of(&file(vec![]), "PWAAT.exe", "", req()).unwrap();
        assert_eq!(plan.island, None);
        assert_eq!(plan.monitor, None);
        assert_eq!(plan.offsets, Offsets::default());
        assert!(plan.lenient);
        assert_eq!(plan.delay_ms, 0);
    }

    #[test]
    fn plan_profile_island_overrides_its_monitor_and_offsets() {
        let mut p = profile("pwaat.exe");
        p.island = Some("l/i".into());
        p.monitor = MonitorChoice::Index(2);
        p.offsets.left = 10;
        let plan = plan_of(&file(vec![p]), "C:\\Games\\PWAAT.exe", "", req()).unwrap();
        assert_eq!(plan.island.as_deref(), Some("l/i"));
        assert_eq!(plan.monitor, None);
        assert_eq!(plan.offsets, Offsets::default());
    }

    #[test]
    fn plan_profile_monitor_and_offsets_apply_without_island() {
        let mut p = profile("PWAAT.exe");
        p.monitor = MonitorChoice::Index(1);
        p.offsets.top = 5;
        p.delay_ms = 250;
        let plan = plan_of(&file(vec![p]), "PWAAT.exe", "", req()).unwrap();
        assert_eq!(plan.monitor, Some(MonitorSel::Index(1)));
        assert_eq!(plan.offsets.top, 5);
        assert_eq!(plan.delay_ms, 250);
    }

    #[test]
    fn plan_request_island_beats_profile_monitor() {
        let mut p = profile("PWAAT.exe");
        p.monitor = MonitorChoice::Index(1);
        let mut rq = req();
        rq.island = Some("a/b".into());
        let plan = plan_of(&file(vec![p]), "PWAAT.exe", "", rq).unwrap();
        assert_eq!(plan.island.as_deref(), Some("a/b"));
        assert_eq!(plan.monitor, None);
    }

    #[test]
    fn plan_request_monitor_beats_profile_island() {
        let mut p = profile("PWAAT.exe");
        p.island = Some("l/i".into());
        let mut rq = req();
        rq.monitor = Some(MonitorSel::Primary);
        let plan = plan_of(&file(vec![p]), "PWAAT.exe", "", rq).unwrap();
        assert_eq!(plan.island, None);
        assert_eq!(plan.monitor, Some(MonitorSel::Primary));
        assert!(!plan.lenient);
    }

    #[test]
    fn plan_use_profile_false_ignores_profile() {
        let mut p = profile("PWAAT.exe");
        p.island = Some("l/i".into());
        p.delay_ms = 99;
        let mut rq = req();
        rq.use_profile = false;
        let plan = plan_of(&file(vec![p]), "PWAAT.exe", "", rq).unwrap();
        assert_eq!(plan.island, None);
        assert_eq!(plan.delay_ms, 0);
    }

    #[test]
    fn plan_rejects_out_of_range_request_values() {
        let mut rq = req();
        rq.delay_ms = Some(u64::MAX);
        assert_eq!(
            build_plan(None, rq).unwrap_err().code,
            ErrorCode::InvalidParams
        );
        let mut rq = req();
        rq.offsets = Some(Offsets {
            left: i32::MAX,
            ..Offsets::default()
        });
        assert_eq!(
            build_plan(None, rq).unwrap_err().code,
            ErrorCode::InvalidParams
        );
        let mut rq = req();
        rq.delay_ms = Some(MAX_DELAY_MS);
        assert!(build_plan(None, rq).is_ok());
    }

    #[test]
    fn plan_clamps_profile_delay() {
        let mut p = profile("a.exe");
        p.delay_ms = u64::MAX;
        let plan = plan_of(&file(vec![p]), "a.exe", "", req()).unwrap();
        assert_eq!(plan.delay_ms, MAX_DELAY_MS);
    }

    #[test]
    fn plan_uses_the_best_match_for_the_window_title() {
        let mut any = profile("a.exe");
        any.delay_ms = 1;
        let mut main = profile("a.exe");
        main.title = Some("Main".into());
        main.delay_ms = 2;
        let f = file(vec![any, main]);
        assert_eq!(plan_of(&f, "a.exe", " MAIN ", req()).unwrap().delay_ms, 2);
        assert_eq!(plan_of(&f, "a.exe", "Other", req()).unwrap().delay_ms, 1);
    }

    #[test]
    fn win32_code_unwraps_facility_7_only() {
        assert_eq!(win32_code(0x8007_0005_u32 as i32), 5);
        assert_eq!(win32_code(0x8000_4005_u32 as i32), 0x8000_4005);
    }

    #[test]
    fn reply_to_a_vanished_client_is_ignored() {
        let (tx, rx) = oneshot::channel();
        drop(rx);
        Reply { id: Id::Num(1), tx }.send(Ok(json!({})));
    }

    #[test]
    fn island_refs_are_stored_canonical() {
        let presets = islands::merged_layouts(&[]);
        assert_eq!(
            canonical_island(&presets, Some("mitades-16-9/derecha".into())), // legacy alias test
            Some("halves-16-9/right".into())
        );
        assert_eq!(
            canonical_island(&presets, Some("halves-16-9/left".into())),
            Some("halves-16-9/left".into())
        );
        // A ref that no longer resolves is kept as stored, so the window stays restorable.
        assert_eq!(
            canonical_island(&presets, Some("gone/x".into())),
            Some("gone/x".into())
        );
        assert_eq!(canonical_island(&presets, None), None);
    }

    #[test]
    fn auto_candidate_style_skips_menus_tooltips_and_untitled_popups() {
        const WS_POPUP: u32 = 0x8000_0000;
        const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
        const WS_EX_TOPMOST: u32 = 0x8;
        // Normal framed top-level window, with or without a title.
        assert!(auto_candidate_style(WS_OVERLAPPEDWINDOW, 0, true));
        assert!(auto_candidate_style(WS_OVERLAPPEDWINDOW, 0, false));
        // A game that is already borderless but has a title.
        assert!(auto_candidate_style(WS_POPUP, 0, true));
        // Menu (#32768-like) and tooltip: popup tool windows without a title.
        assert!(!auto_candidate_style(
            WS_POPUP,
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            false
        ));
        assert!(!auto_candidate_style(WS_POPUP, WS_EX_TOOLWINDOW, true));
        // Untitled popup (splash, drop-down).
        assert!(!auto_candidate_style(WS_POPUP, 0, false));
    }

    #[test]
    fn win32_error_message_is_english_only() {
        let e = Win32Error::Call {
            call: "SetWindowPos",
            source: windows::core::Error::from_hresult(windows::core::HRESULT::from_win32(2)),
        };
        let body = w32(&e, 0);
        assert_eq!(body.message, "SetWindowPos failed (os error 2)");
        assert_eq!(
            body.data.as_ref().and_then(|d| d.get("code")),
            Some(&json!(2))
        );
    }

    #[test]
    fn profile_io_error_message_is_english_only() {
        let e = ProfileError::Io(std::io::Error::from_raw_os_error(5));
        assert_eq!(profile_err(e).message, "I/O: os error 5");
        // Errors that do not come from the OS keep their (English) Rust text.
        let e = ProfileError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        ));
        assert_eq!(
            profile_err(e).message,
            "I/O: stream did not contain valid UTF-8"
        );
    }

    fn temp_state_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bs-engine-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry(hwnd: isize) -> StoredEntry {
        StoredEntry {
            hwnd,
            pid: 1,
            process: "a.exe".into(),
            state: WindowState {
                hwnd,
                style: 0,
                exstyle: 0,
                rect: r(0, 0, 10, 10),
                maximized: false,
            },
            target: None,
            island: None,
            made_topmost: false,
        }
    }

    fn stored(entries: Vec<StoredEntry>) -> Stored {
        Stored {
            entries,
            cursor_clipped: None,
        }
    }

    #[test]
    fn unreadable_state_is_moved_aside_before_it_is_overwritten() {
        let dir = temp_state_dir("aside");
        let path = dir.join("state.json");
        let bad = dir.join("state.json.bad");
        std::fs::write(&bad, "older bad copy").unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        let store = StateStore::open(path.clone());
        let mut unreadable = Some(path.clone());
        save_state(&store, &mut unreadable, &stored(vec![entry(7)])).unwrap();
        assert_eq!(unreadable, None);
        // The newest bad copy replaces the older one, and the new state is written.
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), "{ not json");
        assert_eq!(store.load().unwrap(), stored(vec![entry(7)]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreadable_state_that_cannot_be_moved_is_never_overwritten() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp_state_dir("locked");
        let path = dir.join("state.json");
        std::fs::write(&path, "{ unreadable").unwrap();
        let store = StateStore::open(path.clone());
        let mut unreadable = Some(path.clone());
        {
            // Share mode 0: no other open, rename or delete succeeds while this handle lives.
            let _lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&path)
                .unwrap();
            assert!(save_state(&store, &mut unreadable, &stored(vec![entry(7)])).is_err());
            assert_eq!(unreadable.as_deref(), Some(path.as_path()));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ unreadable");
        assert!(!dir.join("state.json.bad").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn readable_state_is_saved_without_a_bad_copy() {
        let dir = temp_state_dir("plain");
        let store = StateStore::open(dir.join("state.json"));
        let mut unreadable = None;
        save_state(&store, &mut unreadable, &stored(vec![entry(3)])).unwrap();
        assert_eq!(store.load().unwrap(), stored(vec![entry(3)]));
        assert!(!dir.join("state.json.bad").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Runs one request through `handle_ipc` and returns the reply.
    fn ipc_reply(e: &mut Engine, method: &str, params: Value) -> Response {
        let (tx, mut rx) = oneshot::channel();
        e.handle_ipc(
            Request {
                id: Id::Num(1),
                method: method.into(),
                params,
            },
            tx,
        );
        rx.try_recv().expect("reply sent synchronously")
    }

    #[test]
    fn paramless_methods_reject_non_object_params() {
        let mut e = bare_engine();
        for method in ["hello", "restore_all", "list_islands", "get_profiles"] {
            for params in [json!([1, [2]]), json!([]), json!(5), json!("x")] {
                let resp = ipc_reply(&mut e, method, params.clone());
                let body = resp
                    .error
                    .unwrap_or_else(|| panic!("{method} {params} accepted"));
                assert_eq!(body.code, ErrorCode::InvalidParams, "{method} {params}");
            }
        }
    }

    #[test]
    fn hello_accepts_null_and_object_params() {
        let mut e = bare_engine();
        for params in [Value::Null, json!({}), json!({"extra": [1]})] {
            assert!(ipc_reply(&mut e, "hello", params).error.is_none());
        }
    }

    /// An engine with no store, profiles or timer, for logic that only needs `managed`.
    fn bare_engine() -> Engine {
        let (_tx, ipc_rx) = mpsc::channel();
        Engine {
            msg_hwnd: HWND::default(),
            ipc_rx,
            t0: Instant::now(),
            profiles: empty_profiles(),
            profiles_path: None,
            profiles_revision: String::new(),
            store: None,
            state_unreadable: None,
            managed: HashMap::new(),
            diags: Vec::new(),
            user_restored: HashSet::new(),
            auto_failed: HashSet::new(),
            last_foreground: 0,
            clip_held: None,
            clip_asked: None,
            tick_armed: false,
            clip_poll_armed: false,
            status: None,
            menu_dirty: false,
        }
    }

    #[test]
    fn restore_never_applies_a_dead_windows_state_to_a_reused_hwnd() {
        unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            win32::def_window_proc(h, m, w, l)
        }
        // Message-only (HWND_MESSAGE): never shown, owned by this test process.
        let h = win32::create_message_window(proc).unwrap();
        let raw = win32::hwnd_to_isize(h);
        let before = win32::get_styles(h).unwrap();
        let mut engine = bare_engine();
        // Recorded for another process: the hwnd now belongs to a different window.
        let pid = win32::window_pid(h) + 1;
        engine.managed.insert(
            raw,
            Managed {
                state: WindowState {
                    hwnd: raw,
                    style: 0x00CF_0000,
                    exstyle: 0,
                    rect: r(0, 0, 640, 480),
                    maximized: false,
                },
                pid,
                process: "gone.exe".into(),
                target: r(0, 0, 640, 480),
                island: None,
                guard: None,
                watching: false,
                delayed_until: None,
                settling: false,
                reassert_due: None,
                moving: false,
                pending: None,
                forced: None,
                made_topmost: false,
                clip_cursor: false,
            },
        );
        let res = engine
            .restore_request(&RestoreParams {
                window: WindowRef {
                    hwnd: Some(raw),
                    ..WindowRef::default()
                },
            })
            .unwrap();
        assert!(!res.restored);
        assert!(engine.managed.is_empty());
        assert_eq!(win32::get_styles(h).unwrap(), before);
        topmost_is_recorded_readopted_and_cleared(h);
        failed_topmost_is_not_recorded(h);
        ignored_window_is_refused_by_apply_place_and_diagnose(h);
        guard_give_up_answers_one_settle_window_later(h);
        a_size_forced_during_the_wait_is_what_the_reply_reports(h);
        forced_is_the_final_size_off_target_and_the_guards_at_target(h);
        every_exit_during_the_wait_answers_the_reply(h);
        reassert_time_deviation_reaches_the_guard(h);
        a_failed_delayed_style_pass_is_remembered(h);
    }

    /// A delayed style pass that fails (the fake makes `get_styles` fail, the first call of
    /// `write_geometry`) is remembered like a failed immediate apply: the reply fails, the window
    /// is restored and forgotten, and a title change is no longer worth matching.
    fn a_failed_delayed_style_pass_is_remembered(h: HWND) {
        win32::fake::reset();
        let raw = win32::hwnd_to_isize(h);
        let before = win32::get_styles(h).unwrap();
        let (tx, mut rx) = oneshot::channel();
        let mut m = managed_now(h, before.1);
        m.delayed_until = Some(100);
        m.pending = Some(Pending {
            reply: Some(Reply { id: Id::Num(1), tx }),
            started: 0,
            first_dev: None,
            frame_back_seen: false,
            deadline: PENDING_GRACE_MS,
            answer_at: None,
            warnings: Vec::new(),
        });
        let mut e = bare_engine();
        e.managed.insert(raw, m);
        e.tick_at(99);
        assert!(e.managed.contains_key(&raw), "before the deadline");
        assert!(e.auto_failed.is_empty());
        assert!(unanswered(&mut rx));
        desk(|d| d.fail_get_styles = true);
        e.tick_at(100);
        desk(|d| d.fail_get_styles = false);
        assert!(e.auto_failed.contains(&raw), "failure not remembered");
        assert!(!e.managed.contains_key(&raw), "window not restored");
        let failed = rx.try_recv().expect("the reply fails").error;
        assert_eq!(failed.map(|b| b.code), Some(ErrorCode::Win32Error));
        let mut titled = profile("g.exe");
        titled.title_regex = Some("^Main".into());
        assert!(!rename_worth_matching(
            &[titled],
            e.auto_failed.contains(&raw)
        ));
        assert_eq!(win32::get_styles(h).unwrap(), before);
    }

    /// A managed record of `h` (this process) whose original state is its current one, except
    /// for `exstyle`.
    fn managed_now(h: HWND, exstyle: u32) -> Managed {
        let raw = win32::hwnd_to_isize(h);
        let rect = win32::window_rect(h).unwrap();
        Managed {
            state: WindowState {
                hwnd: raw,
                style: win32::get_styles(h).unwrap().0,
                exstyle,
                rect,
                maximized: false,
            },
            pid: win32::window_pid(h),
            process: win32::process_name_of(h).unwrap(),
            target: rect,
            island: None,
            guard: None,
            watching: false,
            delayed_until: None,
            settling: false,
            reassert_due: None,
            moving: false,
            pending: None,
            forced: None,
            made_topmost: false,
            clip_cursor: false,
        }
    }

    /// `made_topmost` through the engine: a `topmost` apply records it in the managed record and
    /// `state.json`, `readopt` brings it back after a crash and the restore of that record is
    /// exact; a window that is already topmost, or a profile without `topmost`, records nothing.
    /// `h` is the calling test's message-only window. On it, `SetWindowPos(HWND_TOPMOST)` was
    /// observed to succeed while `GWL_EXSTYLE` did not show `WS_EX_TOPMOST`, so the real band is
    /// checked by the e2e `topmost` cases instead.
    fn topmost_is_recorded_readopted_and_cleared(h: HWND) {
        let raw = win32::hwnd_to_isize(h);
        let exstyle = win32::get_styles(h).unwrap().1;
        let dir = temp_state_dir("topmost");
        let store = || Some(StateStore::open(dir.join("state.json")));

        let mut e = bare_engine();
        e.store = store();
        e.managed.insert(raw, managed_now(h, exstyle));
        e.make_topmost(raw, true, exstyle).unwrap();
        assert!(e.managed[&raw].made_topmost);
        let mut saved = StateStore::open(dir.join("state.json")).load().unwrap();
        assert!(saved.entries[0].made_topmost, "state.json records it");

        // Crash: a new engine re-adopts the entry (without a target, so nothing is guarded).
        saved.entries[0].target = None;
        StateStore::open(dir.join("state.json"))
            .save(&saved)
            .unwrap();
        let mut e = bare_engine();
        e.store = store();
        e.readopt();
        assert!(e.managed[&raw].made_topmost, "re-adopted with made_topmost");
        let res = e
            .restore_request(&RestoreParams {
                window: WindowRef {
                    hwnd: Some(raw),
                    ..WindowRef::default()
                },
            })
            .unwrap();
        assert!(res.restored && res.exact, "{res:?}");
        assert!(e.managed.is_empty());

        let top_ex = exstyle | window_state::WS_EX_TOPMOST;
        for (want, now_ex) in [(true, top_ex), (false, exstyle)] {
            let mut e = bare_engine();
            e.managed.insert(raw, managed_now(h, now_ex));
            e.make_topmost(raw, want, now_ex).unwrap();
            assert!(
                !e.managed[&raw].made_topmost,
                "want {want}, exstyle {now_ex:#x}"
            );
        }
        assert_eq!(win32::get_styles(h).unwrap().1, exstyle);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A `topmost` apply that fails is rolled back: the error is returned and nothing stays
    /// recorded in the record or `state.json`. `0x0BAD_0BAD` is not a window handle (not a
    /// multiple of 4), so `SetWindowPos` fails on it.
    fn failed_topmost_is_not_recorded(h: HWND) {
        let bogus = 0x0BAD_0BADisize;
        let exstyle = win32::get_styles(h).unwrap().1;
        let dir = temp_state_dir("topmost_fail");
        let mut e = bare_engine();
        e.store = Some(StateStore::open(dir.join("state.json")));
        e.managed.insert(bogus, managed_now(h, exstyle));
        assert!(e.make_topmost(bogus, true, exstyle).is_err());
        assert!(!e.managed[&bogus].made_topmost);
        let saved = StateStore::open(dir.join("state.json")).load().unwrap();
        assert!(
            saved.entries.iter().all(|s| !s.made_topmost),
            "state.json not marked"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    const SET_PROFILES_FILE: &str = r#"{"version":2,
      "layouts":[
        {"id":"l","monitor":0,"_l":1,"islands":[
          {"id":"i","_i":1,"rect":{"x":0,"y":0,"w":0.5,"h":1}},
          {"id":"j","_j":1,"rect":{"x":0.5,"y":0,"w":0.5,"h":1}}]},
        {"id":"u","monitor":0,"_u":1,"islands":[
          {"id":"i","_ui":1,"rect":{"x":0,"y":0,"w":1,"h":1}}]}],
      "profiles":[{"process":"a.exe","_p":1},{"process":"b.exe","_b":1}]}"#;

    /// IPC params text → `parse_params` → `apply_set_profiles` on a `SET_PROFILES_FILE` copy;
    /// returns the call's result and the file bytes afterwards.
    fn set_profiles_call(
        tag: &str,
        params: &str,
    ) -> (Result<SetProfilesResult, ErrorBody>, Vec<u8>) {
        set_profiles_call_on(tag, SET_PROFILES_FILE, params)
    }

    /// [`set_profiles_call`] on a `file` copy.
    fn set_profiles_call_on(
        tag: &str,
        file: &str,
        params: &str,
    ) -> (Result<SetProfilesResult, ErrorBody>, Vec<u8>) {
        let dir = std::env::temp_dir().join(format!("bs-engine-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("profiles.json");
        std::fs::write(&path, file).unwrap();
        let p: SetProfilesParams =
            crate::ipc::parse_params(serde_json::from_str(params).unwrap()).unwrap();
        let res = Engine::apply_set_profiles(&path, p).map(|(_, r)| r);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        (res, bytes)
    }

    fn codes(warnings: &Value) -> Vec<&str> {
        warnings
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w["code"].as_str())
            .collect()
    }

    #[test]
    fn set_profiles_blocks_only_the_keys_it_wrote() {
        const OLD: &str =
            r#"{"version":2,"profiles":[{"process":"a.exe","title":"x","title_regex":"y"}]}"#;
        let (res, _) = set_profiles_call_on(
            "key-other",
            OLD,
            r#"{"profiles":[{"process":"A.exe","title":"Other"}]}"#,
        );
        let r = res.unwrap();
        assert_eq!(codes(&json!(r.warnings)), ["title_rule_conflict"]);
        let (res, bytes) = set_profiles_call_on(
            "key-same",
            OLD,
            r#"{"profiles":[{"process":"a.exe","title":" X ","title_regex":"y","delay_ms":1}]}"#,
        );
        let e = res.unwrap_err();
        assert_eq!(e.code, ErrorCode::ProfileError);
        assert_eq!(codes(&e.data.unwrap()["warnings"]), ["title_rule_conflict"]);
        assert_eq!(bytes, OLD.as_bytes());
    }

    #[test]
    fn set_profiles_remove_by_string_or_object() {
        const TWO: &str = r#"{"version":2,"profiles":[{"process":"a.exe"},{"process":"a.exe","title":"T"},{"process":"a.exe","title_regex":"R"}]}"#;
        // (title, title_regex) of each profile left on disk.
        let left = |tag: &str, params: &str| {
            let (res, bytes) = set_profiles_call_on(tag, TWO, params);
            res.unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            v["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p["title"].clone(), p["title_regex"].clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            left("rm-str", r#"{"remove":["a.exe"]}"#),
            [(json!("T"), Value::Null), (Value::Null, json!("R"))]
        );
        assert_eq!(
            left(
                "rm-obj",
                r#"{"remove":[{"process":"a.exe","title":"t"},{"process":"a.exe","title_regex":"R"}]}"#,
            ),
            [(Value::Null, Value::Null)]
        );
    }

    #[test]
    fn auto_profile_on_rename_needs_a_title_rule() {
        let mut titled = profile("g.exe");
        titled.title = Some("Main".into());
        let mut off = profile("g.exe");
        off.title = Some("Launcher".into());
        off.enabled = false;
        let ps = [profile("g.exe"), titled, off];
        let auto = |title: &str, renamed: bool| {
            auto_profile(&ps, "g.exe", title, renamed).map(|p| p.title.as_deref())
        };
        assert_eq!(auto("Loading", false), Some(None));
        assert_eq!(auto("Loading", true), None);
        assert_eq!(auto("main", true), Some(Some("Main")));
        assert_eq!(auto("main", false), Some(Some("Main")));
        assert_eq!(auto("launcher", false), None);
        assert_eq!(auto("launcher", true), None);
    }

    #[test]
    fn a_rename_is_matched_only_with_title_rules_and_no_earlier_auto_failure() {
        let mut titled = profile("g.exe");
        titled.title_regex = Some("^Main".into());
        // No profile has a title rule: a rename can never change the outcome.
        assert!(!rename_worth_matching(&[profile("g.exe")], false));
        assert!(rename_worth_matching(
            &[profile("g.exe"), titled.clone()],
            false
        ));
        // Its automatic apply failed already: a title change does not retry it.
        assert!(!rename_worth_matching(&[titled], true));
    }

    #[test]
    fn a_failed_auto_apply_is_remembered() {
        let mut e = bare_engine();
        // HWND_NOTOPMOST: never a window, so nothing on the desktop is touched.
        let raw = -2;
        e.apply_auto(win32::hwnd_from_isize(raw), Ok(Plan::default()));
        assert!(e.auto_failed.contains(&raw));
    }

    #[test]
    fn an_auto_failure_is_remembered_unless_busy() {
        let mut e = bare_engine();
        e.remember_auto_failure(7, &err(ErrorCode::Busy, "busy"));
        assert!(e.auto_failed.is_empty());
        assert_eq!(e.status, None);
        let msg = "SetWindowLongPtrW(GWL_STYLE) failed (os error 5)";
        e.remember_auto_failure(7, &err(ErrorCode::Win32Error, msg));
        assert!(e.auto_failed.contains(&7));
        assert_eq!(e.status.as_deref(), Some(msg));
    }

    #[test]
    fn tray_apply_skips_windows_whose_best_match_is_disabled() {
        let mut launcher = profile("g.exe");
        launcher.title = Some("Launcher".into());
        launcher.enabled = false;
        let ps = [profile("g.exe"), launcher];
        assert!(tray_profile(&ps, "C:\\G\\g.exe", "Game", "G.EXE").is_some());
        assert!(tray_profile(&ps, "g.exe", "launcher", "g.exe").is_none());
        assert!(tray_profile(&ps, "g.exe", "Game", "other.exe").is_none());
    }

    /// IPC params text → `parse_params` → `apply_set_profiles` → the saved file as JSON.
    fn set_profiles_saved(tag: &str, params: &str) -> Value {
        let (res, bytes) = set_profiles_call(tag, params);
        res.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn set_profiles_stale_expected_revision_is_a_conflict_and_leaves_the_file() {
        let (res, bytes) = set_profiles_call(
            "stale",
            r#"{"expected_revision":"stale","profiles":[{"process":"c.exe"}]}"#,
        );
        assert_eq!(res.unwrap_err().code, ErrorCode::RevisionConflict);
        assert_eq!(bytes, SET_PROFILES_FILE.as_bytes());
    }

    #[test]
    fn set_profiles_blocking_warning_is_rejected_and_leaves_the_file() {
        let (res, bytes) = set_profiles_call(
            "reject",
            r#"{"layouts":[{"id":"l","monitor":0,"islands":[
                {"id":"i","rect":{"x":0,"y":0,"w":0.5,"h":1}},
                {"id":"i","rect":{"x":0.5,"y":0,"w":0.5,"h":1}}]}]}"#,
        );
        let e = res.unwrap_err();
        assert_eq!(e.code, ErrorCode::ProfileError);
        let data = e.data.unwrap();
        let codes: Vec<&str> = data["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w["code"].as_str())
            .collect();
        assert_eq!(codes, ["duplicate_island"]);
        assert_eq!(bytes, SET_PROFILES_FILE.as_bytes());
    }

    #[test]
    fn set_profiles_returns_the_revision_of_the_saved_file() {
        let before = profiles::revision(SET_PROFILES_FILE.as_bytes());
        let (res, bytes) = set_profiles_call(
            "revision",
            &format!(r#"{{"expected_revision":"{before}","profiles":[{{"process":"c.exe"}}]}}"#),
        );
        let revision = res.unwrap().revision;
        assert_ne!(revision, before);
        assert_eq!(revision, profiles::revision(&bytes));
    }

    #[test]
    fn set_profiles_replace_extras_stores_sent_items_as_sent() {
        let v = set_profiles_saved(
            "replace",
            r#"{"replace_extras":true,
              "layouts":[{"id":"l","monitor":0,"islands":[
                {"id":"i","rect":{"x":0,"y":0,"w":0.5,"h":1}},
                {"id":"j","rect":{"x":0.5,"y":0,"w":0.5,"h":1}}]}],
              "profiles":[{"process":"a.exe"}]}"#,
        );
        assert!(v["layouts"][0].get("_l").is_none());
        assert!(v["layouts"][0]["islands"][0].get("_i").is_none());
        assert!(v["layouts"][0]["islands"][1].get("_j").is_none());
        assert!(v["profiles"][0].get("_p").is_none());
        assert_eq!(v["layouts"][1]["_u"], 1);
        assert_eq!(v["layouts"][1]["islands"][0]["_ui"], 1);
        assert_eq!(v["profiles"][1]["_b"], 1);
    }

    #[test]
    fn set_profiles_without_replace_extras_carries_extras_over() {
        let v = set_profiles_saved(
            "carry",
            r#"{"layouts":[{"id":"l","monitor":0,"islands":[
                {"id":"i","rect":{"x":0,"y":0,"w":0.5,"h":1}},
                {"id":"j","rect":{"x":0.5,"y":0,"w":0.5,"h":1}}]}],
              "profiles":[{"process":"a.exe"}]}"#,
        );
        assert_eq!(v["layouts"][0]["_l"], 1);
        assert_eq!(v["layouts"][0]["islands"][0]["_i"], 1);
        assert_eq!(v["layouts"][0]["islands"][1]["_j"], 1);
        assert_eq!(v["profiles"][0]["_p"], 1);
        assert_eq!(v["layouts"][1]["_u"], 1);
        assert_eq!(v["profiles"][1]["_b"], 1);
    }

    #[test]
    fn set_profiles_adds_an_ignore_entry_and_returns_the_saved_revision() {
        let (res, bytes) = set_profiles_call(
            "ignore-add",
            r#"{"ignore":[{"process":"Game.exe","_n":1},{"class":"UnityWndClass"}]}"#,
        );
        let r = res.unwrap();
        assert_eq!(r.revision, profiles::revision(&bytes));
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            v["ignore"],
            json!([{"process": "Game.exe", "_n": 1}, {"class": "UnityWndClass"}])
        );
        assert_eq!(v["version"], 2);
    }

    #[test]
    fn set_profiles_rejects_a_bad_ignore_entry_it_wrote_and_leaves_the_file() {
        let (res, bytes) = set_profiles_call("ignore-bad", r#"{"ignore":[{"process":" "}]}"#);
        let e = res.unwrap_err();
        assert_eq!(e.code, ErrorCode::ProfileError);
        let data = e.data.unwrap();
        assert_eq!(codes(&data["warnings"]), ["bad_ignore_entry"]);
        assert_eq!(
            data["warnings"][0]["data"],
            json!({"ignore": {"process": " "}})
        );
        assert_eq!(bytes, SET_PROFILES_FILE.as_bytes());
    }

    #[test]
    fn a_bad_ignore_entry_already_on_disk_only_warns() {
        const OLD: &str = r#"{"version":2,"ignore":[{},{"class":"C"},{"class":"c"}]}"#;
        let (res, bytes) =
            set_profiles_call_on("ignore-old", OLD, r#"{"ignore":[{"process":"a.exe"}]}"#);
        let r = res.unwrap();
        assert_eq!(
            codes(&json!(r.warnings)),
            ["bad_ignore_entry", "duplicate_ignore"]
        );
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["ignore"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn set_profiles_remove_ignore_deletes_only_that_key() {
        const OLD: &str = r#"{"version":2,"ignore":[{"process":"a.exe"},
          {"process":"a.exe","class":"C"},{"class":"D"}]}"#;
        let (res, bytes) = set_profiles_call_on(
            "ignore-rm",
            OLD,
            r#"{"remove_ignore":[{"process":"A.EXE"},{"class":"d"}]}"#,
        );
        res.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["ignore"], json!([{"process": "a.exe", "class": "C"}]));
    }

    #[test]
    fn set_profiles_without_ignore_writes_no_ignore_key() {
        let (res, bytes) =
            set_profiles_call("ignore-none", r#"{"profiles":[{"process":"c.exe"}]}"#);
        res.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(v.get("ignore").is_none());
    }

    #[test]
    fn list_windows_hides_only_unmanaged_ignored_windows_unless_asked() {
        // (ignored, managed, include_ignored) → listed
        assert!(listed(false, false, false));
        assert!(!listed(true, false, false));
        assert!(listed(true, true, false));
        assert!(listed(true, false, true));
    }

    /// Lesson of #79: the list reaches the engine through `set_profiles`, and `apply`, `place`
    /// and `diagnose` refuse `h` (a message-only window of this process), by process and by
    /// class. Called from the test that owns the window: its class registers once per process.
    fn ignored_window_is_refused_by_apply_place_and_diagnose(h: HWND) {
        let raw = win32::hwnd_to_isize(h);
        let before = win32::get_styles(h).unwrap();
        let process = win32::process_name_of(h).unwrap();
        let class = win32::window_class(h);
        let window = json!({"hwnd": raw});
        for (tag, entry) in [
            ("process", json!({"process": process})),
            ("class", json!({"class": class})),
        ] {
            let dir = std::env::temp_dir()
                .join(format!("bs-engine-ignored-{tag}-{}", std::process::id()));
            let mut e = bare_engine();
            e.profiles_path = Some(dir.join("profiles.json"));
            // Not ignored yet: the hidden window fails later, so the filter comes first.
            let res = ipc_reply(&mut e, "apply", json!({ "window": window }));
            assert_eq!(res.error.unwrap().code, ErrorCode::WindowNotFound, "{tag}");
            let set = ipc_reply(&mut e, "set_profiles", json!({ "ignore": [entry] }));
            assert!(set.error.is_none(), "{tag}: {:?}", set.error);
            for (method, params) in [
                ("apply", json!({ "window": window })),
                (
                    "place",
                    json!({ "window": window, "island": "halves-16-9/left" }),
                ),
            ] {
                let r = ipc_reply(&mut e, method, params).result;
                let r = r.unwrap_or_else(|| panic!("{tag} {method}: no result"));
                assert_eq!(
                    (&r["applied"], &r["reason"]),
                    (&json!(false), &json!("excluded")),
                    "{tag} {method}"
                );
            }
            let res = ipc_reply(&mut e, "diagnose", json!({ "window": window }));
            assert_eq!(res.error.unwrap().code, ErrorCode::ExcludedProcess, "{tag}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
        assert!(win32::get_styles(h).unwrap() == before);
    }

    // ---------------------------------------------------------------- mouse lock
    //
    // The Win32 clip, foreground and client-area calls are the in-memory `win32::fake` desktop
    // under `cfg(test)`, so these cases drive the engine without touching the real cursor.
    // The managed windows are fake handles (never a real window); `is_window` is false for them.

    const GAME: isize = 0x1000;
    const OTHER: isize = 0x2000;

    fn client() -> Rect {
        r(100, 50, 1380, 770)
    }

    fn fake_managed(raw: isize, clip_cursor: bool) -> Managed {
        Managed {
            state: WindowState {
                hwnd: raw,
                style: 0,
                exstyle: 0,
                rect: r(0, 0, 640, 480),
                maximized: false,
            },
            pid: 1,
            process: "game.exe".into(),
            target: r(0, 0, 640, 480),
            island: None,
            guard: None,
            watching: false,
            delayed_until: None,
            settling: false,
            reassert_due: None,
            moving: false,
            pending: None,
            forced: None,
            made_topmost: false,
            clip_cursor,
        }
    }

    fn desk<R>(f: impl FnOnce(&mut win32::fake::Desktop) -> R) -> R {
        win32::fake::with(f)
    }

    /// An engine keeping its state in a temp dir and managing `GAME` (with `clip_cursor`
    /// `clip`), on a fresh fake desktop where `GAME` has the focus and a `client()` area. The
    /// fake records what `state.json` held each time the cursor was clipped.
    fn clip_engine(tag: &str, clip: bool) -> (Engine, PathBuf) {
        win32::fake::reset();
        SAVES.with(|s| s.set(0));
        let dir = temp_state_dir(tag);
        let mut e = bare_engine();
        e.store = Some(StateStore::open(dir.join("state.json")));
        e.managed.insert(GAME, fake_managed(GAME, clip));
        desk(|d| {
            d.foreground = GAME;
            d.clients.insert(GAME, client());
            d.probe = Some(dir.join("state.json"));
        });
        (e, dir)
    }

    fn saves() -> u32 {
        SAVES.with(|s| s.get())
    }

    fn saved_clip(dir: &Path) -> Option<Rect> {
        StateStore::open(dir.join("state.json"))
            .load()
            .unwrap()
            .cursor_clipped
    }

    /// The cursor is free and nothing is recorded.
    fn assert_free(e: &Engine, dir: &Path, what: &str) {
        assert_eq!(desk(|d| d.clip), win32::fake::SCREEN, "{what}: cursor");
        assert_eq!(e.clip_held, None, "{what}: held clip");
        assert_eq!(saved_clip(dir), None, "{what}: state.json");
    }

    /// What the foreground-change event does: queue it, run the loop's drain.
    fn focus_moves_to(e: &mut Engine, raw: isize) {
        desk(|d| d.foreground = raw);
        EVENTS.with_borrow_mut(|q| q.push(Event::Window(raw)));
        e.drain();
    }

    #[test]
    fn the_foreground_window_confines_the_cursor_and_our_rect_is_on_disk_first() {
        let (mut e, dir) = clip_engine("clip_on", true);
        e.sync_clip();
        assert_eq!(desk(|d| d.clip), client());
        assert_eq!(e.clip_held, Some(client()));
        assert_eq!(saved_clip(&dir), Some(client()));
        // Recorded before the change: what state.json held when ClipCursor ran.
        let at_clip = desk(|d| d.probed.clone());
        assert_eq!(at_clip.len(), 1, "one ClipCursor call");
        let on_disk: Stored = serde_json::from_str(at_clip[0].as_deref().unwrap()).unwrap();
        assert_eq!(on_disk.cursor_clipped, Some(client()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn nothing_is_confined_unless_the_foreground_window_wants_it_and_is_placed() {
        let case = |tag: &str, clip: bool, setup: &dyn Fn(&mut Engine)| {
            let (mut e, dir) = clip_engine(tag, clip);
            setup(&mut e);
            e.sync_clip();
            assert_free(&e, &dir, tag);
            assert!(
                desk(|d| d.clip_calls.is_empty()),
                "{tag}: no ClipCursor call"
            );
            std::fs::remove_dir_all(dir).unwrap();
        };
        case("no_flag", false, &|_| {});
        case("background", true, &|_| desk(|d| d.foreground = OTHER));
        case("not_managed", true, &|e| {
            desk(|d| d.foreground = OTHER);
            e.managed.insert(GAME + 4, fake_managed(GAME + 4, false));
        });
        case("style_pass_pending", true, &|e| {
            e.managed.get_mut(&GAME).unwrap().delayed_until = Some(60_000);
        });
        case("empty_client", true, &|_| {
            desk(|d| d.clients.insert(GAME, r(5, 5, 5, 5)));
        });
        case("off_screen", true, &|_| {
            desk(|d| d.clients.insert(GAME, r(2000, 0, 2600, 500)));
        });
        case("client_unreadable", true, &|_| {
            desk(|d| d.clients.remove(&GAME));
        });

        // Once the delayed style pass is done, the same window is confined.
        let (mut e, dir) = clip_engine("style_pass_done", true);
        e.managed.get_mut(&GAME).unwrap().delayed_until = Some(60_000);
        e.sync_clip();
        e.managed.get_mut(&GAME).unwrap().delayed_until = None;
        e.sync_clip();
        assert_eq!(desk(|d| d.clip), client());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn losing_the_focus_frees_the_cursor_and_regaining_it_confines_again() {
        let (mut e, dir) = clip_engine("clip_focus", true);
        // Whatever clip was in force before ours (the game's own, say) is never put back.
        desk(|d| d.clip = r(10, 10, 500, 500));
        focus_moves_to(&mut e, GAME);
        assert_eq!(desk(|d| d.clip), client());
        assert_eq!(saved_clip(&dir), Some(client()));

        focus_moves_to(&mut e, OTHER);
        assert_free(&e, &dir, "released");
        assert_eq!(
            desk(|d| d.clip_calls.last().copied()),
            Some(None),
            "ClipCursor(NULL)"
        );

        focus_moves_to(&mut e, GAME);
        assert_eq!(desk(|d| d.clip), client());
        assert_eq!(e.clip_held, Some(client()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_clip_somebody_else_set_after_ours_is_left_alone_and_only_our_record_goes() {
        let (mut e, dir) = clip_engine("clip_foreign", true);
        e.sync_clip();
        let theirs = r(10, 10, 500, 500);
        desk(|d| d.clip = theirs);
        let calls = desk(|d| d.clip_calls.len());
        focus_moves_to(&mut e, OTHER);
        assert_eq!(desk(|d| d.clip), theirs, "their clip stays");
        assert_eq!(desk(|d| d.clip_calls.len()), calls, "no ClipCursor call");
        assert_eq!((e.clip_held, saved_clip(&dir)), (None, None));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_clip_hanging_off_the_screen_is_trimmed_before_it_is_recorded_once() {
        // (client area off the screen, what Windows keeps of it)
        for (tag, client, trimmed) in [
            ("left", r(-100, 0, 500, 500), r(0, 0, 500, 500)),
            (
                "right_bottom",
                r(1600, 800, 2200, 1300),
                r(1600, 800, 1920, 1080),
            ),
        ] {
            let (mut e, dir) = clip_engine(&format!("clip_trimmed_{tag}"), true);
            desk(|d| d.clients.insert(GAME, client));
            e.sync_clip();
            assert_eq!(saves(), 1, "{tag}: one write on acquire");
            assert_eq!(desk(|d| d.clip_calls.clone()), [Some(trimmed)], "{tag}");
            let at_clip = desk(|d| d.probed.clone());
            assert_eq!(at_clip.len(), 1, "{tag}: one ClipCursor call");
            let on_disk: Stored = serde_json::from_str(at_clip[0].as_deref().unwrap()).unwrap();
            assert_eq!(
                on_disk.cursor_clipped,
                Some(trimmed),
                "{tag}: on disk first"
            );
            assert_eq!(desk(|d| d.clip), trimmed, "{tag}");
            assert_eq!(e.clip_held, Some(trimmed), "{tag}");
            assert_eq!(saved_clip(&dir), Some(trimmed), "{tag}");

            focus_moves_to(&mut e, GAME);
            focus_moves_to(&mut e, GAME);
            assert_eq!(saves(), 1, "{tag}: later syncs write nothing");
            assert_eq!(desk(|d| d.clip_calls.len()), 3, "{tag}: still renewed");

            focus_moves_to(&mut e, OTHER);
            assert_free(&e, &dir, tag);
            assert_eq!(saves(), 2, "{tag}: the release writes once");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_window_moved_off_the_screen_releases_the_clip() {
        let (mut e, dir) = clip_engine("clip_moved_off", true);
        e.sync_clip();
        assert_eq!(desk(|d| d.clip), client());
        desk(|d| d.clients.insert(GAME, r(2000, 0, 2600, 500)));
        EVENTS.with_borrow_mut(|q| q.push(Event::MoveSize(GAME, false)));
        e.drain();
        assert_free(&e, &dir, "moved off");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_metric_that_disagrees_with_windows_still_records_the_clip_in_force() {
        let (mut e, dir) = clip_engine("clip_disagree", true);
        // The metric claims a wider screen than the one Windows trims to.
        desk(|d| {
            d.screen = r(-500, 0, 1920, 1080);
            d.clients.insert(GAME, r(-100, 0, 500, 500));
        });
        e.sync_clip();
        let in_force = r(0, 0, 500, 500);
        assert_eq!(desk(|d| d.clip), in_force);
        assert_eq!(e.clip_held, Some(in_force));
        assert_eq!(saved_clip(&dir), Some(in_force));
        focus_moves_to(&mut e, OTHER);
        assert_free(&e, &dir, "released");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_end_of_a_drag_or_resize_renews_the_clip_and_its_record() {
        let (mut e, dir) = clip_engine("clip_move", true);
        e.sync_clip();
        let moved = r(200, 100, 1480, 820);
        desk(|d| d.clients.insert(GAME, moved));
        EVENTS.with_borrow_mut(|q| q.push(Event::MoveSize(GAME, true)));
        e.drain();
        assert_eq!(desk(|d| d.clip), client(), "nothing changes while dragging");
        EVENTS.with_borrow_mut(|q| q.push(Event::MoveSize(GAME, false)));
        e.drain();
        assert_eq!(desk(|d| d.clip), moved);
        assert_eq!(e.clip_held, Some(moved));
        assert_eq!(saved_clip(&dir), Some(moved));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restore_restore_all_a_closed_window_and_shutdown_release_the_clip() {
        type Release = fn(&mut Engine);
        let ways: [(&str, Release); 4] = [
            ("restore", |e| {
                assert!(e.restore_window(GAME).is_some());
            }),
            ("restore_all", |e| {
                e.restore_all_user();
            }),
            ("closed", |e| e.prune()),
            ("shutdown", |e| e.shutdown()),
        ];
        for (tag, release) in ways {
            let (mut e, dir) = clip_engine(&format!("clip_end_{tag}"), true);
            e.sync_clip();
            assert_eq!(desk(|d| d.clip), client(), "{tag}: confined first");
            release(&mut e);
            assert!(e.managed.is_empty(), "{tag}");
            assert_free(&e, &dir, tag);
            std::fs::remove_dir_all(dir).unwrap();
        }

        // Restoring another window leaves the lock of the focused one alone.
        let (mut e, dir) = clip_engine("clip_other_restore", true);
        let second = GAME + 4;
        e.managed.insert(second, fake_managed(second, true));
        desk(|d| {
            d.foreground = second;
            d.clients.insert(second, r(0, 0, 640, 360));
        });
        e.sync_clip();
        assert_eq!(desk(|d| d.clip), r(0, 0, 640, 360));
        assert!(e.restore_window(GAME).is_some());
        assert_eq!(desk(|d| d.clip), r(0, 0, 640, 360));
        assert_eq!(e.clip_held, Some(r(0, 0, 640, 360)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn startup_releases_our_clip_a_dead_resident_left_but_not_somebody_elses() {
        // (what the record says, what is on the desktop now, what must be on it after)
        let ours = client();
        let theirs = r(10, 10, 500, 500);
        for (record, now, after) in [
            (ours, ours, win32::fake::SCREEN),
            (ours, theirs, theirs),
            (ours, win32::fake::SCREEN, win32::fake::SCREEN),
        ] {
            win32::fake::reset();
            let dir = temp_state_dir("clip_startup");
            let store = StateStore::open(dir.join("state.json"));
            store
                .save(&Stored {
                    entries: vec![],
                    cursor_clipped: Some(record),
                })
                .unwrap();
            desk(|d| d.clip = now);
            let mut e = bare_engine();
            e.store = Some(StateStore::open(dir.join("state.json")));
            e.readopt();
            assert_eq!(desk(|d| d.clip), after, "desktop {now:?}");
            assert_eq!((e.clip_held, saved_clip(&dir)), (None, None), "{now:?}");
            std::fs::remove_dir_all(dir).unwrap();
        }

        // A state file without the record never touches the cursor.
        win32::fake::reset();
        let dir = temp_state_dir("clip_startup_none");
        let mut e = bare_engine();
        e.store = Some(StateStore::open(dir.join("state.json")));
        e.readopt();
        assert!(desk(|d| d.clip_calls.is_empty()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_startup_release_that_fails_keeps_the_record_and_the_normal_path_retries() {
        win32::fake::reset();
        let dir = temp_state_dir("clip_startup_fail");
        StateStore::open(dir.join("state.json"))
            .save(&Stored {
                entries: vec![],
                cursor_clipped: Some(client()),
            })
            .unwrap();
        desk(|d| {
            d.clip = client();
            d.fail_clip = true;
        });
        let mut e = bare_engine();
        e.store = Some(StateStore::open(dir.join("state.json")));
        e.readopt();
        assert_eq!(desk(|d| d.clip), client(), "still confined");
        assert_eq!(e.clip_held, Some(client()), "still held");
        assert_eq!(saved_clip(&dir), Some(client()), "still recorded");
        assert!(e.take_status().is_some_and(|s| s.contains("mouse lock")));

        desk(|d| d.fail_clip = false);
        e.sync_clip();
        assert_free(&e, &dir, "retried");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unreadable_state_file_still_releases_the_clip_it_records() {
        let rect = serde_json::to_string(&client()).unwrap();
        let theirs = r(10, 10, 500, 500);
        // An engine started over `body` while the desktop clip is `now` (`fail`: ClipCursor fails).
        let start = |tag: &str, body: &str, now: Rect, fail: bool| {
            win32::fake::reset();
            let dir = temp_state_dir(tag);
            std::fs::write(dir.join("state.json"), body).unwrap();
            desk(|d| {
                d.clip = now;
                d.fail_clip = fail;
            });
            let mut e = bare_engine();
            e.store = Some(StateStore::open(dir.join("state.json")));
            e.readopt();
            (e, dir)
        };
        let broken = format!(r#"{{"entries":"broken","cursor_clipped":{rect}}}"#);

        // (a) our rect is still in force: freed, though nothing else of the file is read.
        let (mut e, dir) = start("unreadable_ours", &broken, client(), false);
        assert_eq!(desk(|d| d.clip), win32::fake::SCREEN, "cursor");
        assert_eq!(desk(|d| d.clip_calls.clone()), [None]);
        assert_eq!(e.clip_held, None);
        assert!(e.managed.is_empty(), "nothing re-adopted");
        assert!(e.take_status().is_some_and(|s| s.starts_with("state:")));
        std::fs::remove_dir_all(dir).unwrap();

        // (b) another program's clip is in force: not ours to undo.
        let (e, dir) = start("unreadable_theirs", &broken, theirs, false);
        assert_eq!(desk(|d| d.clip), theirs);
        assert!(desk(|d| d.clip_calls.is_empty()), "no ClipCursor call");
        assert_eq!(e.clip_held, None);
        std::fs::remove_dir_all(dir).unwrap();

        // (c) not JSON, or not readable at all: nothing to act on.
        let (e, dir) = start(
            "unreadable_truncated",
            r#"{"cursor_clipped":"#,
            client(),
            false,
        );
        assert_eq!(desk(|d| d.clip), client());
        assert!(desk(|d| d.clip_calls.is_empty()), "truncated JSON");
        assert_eq!(e.clip_held, None);
        std::fs::remove_dir_all(dir).unwrap();
        win32::fake::reset();
        let dir = temp_state_dir("unreadable_dir");
        std::fs::create_dir(dir.join("state.json")).unwrap();
        desk(|d| d.clip = client());
        let mut e = bare_engine();
        e.store = Some(StateStore::open(dir.join("state.json")));
        e.readopt();
        assert!(desk(|d| d.clip_calls.is_empty()), "unreadable file");
        assert_eq!(e.clip_held, None);
        assert!(e.take_status().is_some_and(|s| s.starts_with("state:")));
        std::fs::remove_dir_all(dir).unwrap();

        // (d) no record, or a malformed one.
        for (tag, body) in [
            ("null", r#"{"entries":"broken","cursor_clipped":null}"#),
            (
                "malformed",
                r#"{"entries":"broken","cursor_clipped":{"left":"x"}}"#,
            ),
            ("absent", r#"{"entries":"broken"}"#),
        ] {
            let (e, dir) = start(&format!("unreadable_{tag}"), body, client(), false);
            assert_eq!(desk(|d| d.clip), client(), "{tag}");
            assert!(
                desk(|d| d.clip_calls.is_empty()),
                "{tag}: no ClipCursor call"
            );
            assert_eq!(e.clip_held, None, "{tag}");
            std::fs::remove_dir_all(dir).unwrap();
        }

        // (e) the release fails: the record is kept, moved to `.bad`, written to the new file,
        // and the normal path frees the cursor later.
        let (mut e, dir) = start("unreadable_fail", &broken, client(), true);
        assert_eq!(desk(|d| d.clip), client(), "still confined");
        assert_eq!(e.clip_held, Some(client()), "still held");
        assert!(e.take_status().is_some_and(|s| s.contains("mouse lock")));
        assert!(e.persist());
        assert!(dir.join("state.json.bad").exists(), "old file kept aside");
        assert_eq!(saved_clip(&dir), Some(client()), "still recorded");
        desk(|d| {
            d.fail_clip = false;
            d.foreground = OTHER;
        });
        e.sync_clip();
        assert_free(&e, &dir, "retried");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn clip_poll(e: &mut Engine) {
        EVENTS.with_borrow_mut(|q| q.push(Event::ClipPoll));
        e.drain();
    }

    fn clip_timer() -> Option<u32> {
        desk(|d| d.timers.get(&TIMER_CLIP).copied())
    }

    #[test]
    fn the_clip_poll_is_armed_only_while_a_clip_is_held() {
        let (mut e, dir) = clip_engine("poll_armed", true);
        e.drain();
        assert_eq!(clip_timer(), None, "nothing clipped");
        e.sync_clip();
        e.drain();
        assert_eq!(clip_timer(), Some(CLIP_POLL_MS), "clip held");
        focus_moves_to(&mut e, OTHER);
        assert_eq!(clip_timer(), None, "released");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_foreground_change_no_event_reports_is_caught_by_the_clip_poll() {
        // No foreground window at all, and a window the watcher filters out (not managed).
        for (tag, foreground) in [("null", 0), ("unmanaged", OTHER)] {
            let (mut e, dir) = clip_engine(&format!("poll_fg_{tag}"), true);
            e.sync_clip();
            e.drain();
            assert_eq!(desk(|d| d.clip), client(), "{tag}: confined first");
            desk(|d| d.foreground = foreground);
            clip_poll(&mut e);
            assert_free(&e, &dir, tag);
            assert_eq!(clip_timer(), None, "{tag}: poll stopped");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn the_clip_poll_changes_nothing_while_the_clip_is_right() {
        let (mut e, dir) = clip_engine("poll_steady", true);
        e.sync_clip();
        e.drain();
        let (calls, writes) = (desk(|d| d.clip_calls.len()), saves());
        for _ in 0..3 {
            clip_poll(&mut e);
        }
        assert_eq!(desk(|d| d.clip_calls.len()), calls, "no ClipCursor call");
        assert_eq!(saves(), writes, "no write");

        // A clip another program set after ours is never overwritten by a poll.
        let theirs = r(10, 10, 500, 500);
        desk(|d| d.clip = theirs);
        clip_poll(&mut e);
        assert_eq!(desk(|d| d.clip), theirs);
        assert_eq!(desk(|d| d.clip_calls.len()), calls, "still no call");
        assert_eq!((saves(), e.clip_held), (writes, Some(client())));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_clip_poll_leaves_alone_a_clip_windows_trimmed_differently_from_the_metric() {
        let (mut e, dir) = clip_engine("poll_disagree", true);
        // The metric claims a wider screen than the one Windows trims to: the rect asked for
        // never equals the one Windows keeps.
        desk(|d| {
            d.screen = r(-500, 0, 1920, 1080);
            d.clients.insert(GAME, r(-100, 0, 500, 500));
        });
        e.sync_clip();
        e.drain();
        let in_force = r(0, 0, 500, 500);
        assert_eq!(desk(|d| d.clip), in_force);
        let (calls, writes) = (desk(|d| d.clip_calls.len()), saves());
        for _ in 0..4 {
            clip_poll(&mut e);
        }
        assert_eq!(desk(|d| d.clip_calls.len()), calls, "no ClipCursor call");
        assert_eq!(saves(), writes, "no write");

        // Another program's clip is never overwritten by a poll.
        let theirs = r(10, 10, 500, 500);
        desk(|d| d.clip = theirs);
        clip_poll(&mut e);
        assert_eq!(desk(|d| d.clip), theirs);
        assert_eq!(desk(|d| d.clip_calls.len()), calls, "still no call");
        assert_eq!(saves(), writes, "still no write");

        // A real change of the rect asked for is followed.
        desk(|d| {
            d.clip = in_force;
            d.clients.insert(GAME, r(-100, 0, 600, 500));
        });
        clip_poll(&mut e);
        assert_eq!(desk(|d| d.clip), r(0, 0, 600, 500));
        assert_eq!(desk(|d| d.clip_calls.len()), calls + 1, "re-clipped once");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_clip_timer_is_set_once_while_the_clip_stays_held() {
        let (mut e, dir) = clip_engine("poll_timer_once", true);
        e.sync_clip();
        e.drain();
        for _ in 0..3 {
            e.sync_clip();
            e.sync_timer();
            clip_poll(&mut e);
            focus_moves_to(&mut e, GAME);
        }
        let sets = desk(|d| d.timer_sets.iter().filter(|&&id| id == TIMER_CLIP).count());
        let kills = desk(|d| d.timer_kills.iter().filter(|&&id| id == TIMER_CLIP).count());
        assert_eq!((sets, kills), (1, 0), "armed once, never killed");
        focus_moves_to(&mut e, OTHER);
        assert_eq!(
            desk(|d| d.timer_kills.iter().filter(|&&id| id == TIMER_CLIP).count()),
            1
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_clip_poll_follows_a_window_that_moved_without_a_drag_event() {
        let (mut e, dir) = clip_engine("poll_moved", true);
        e.sync_clip();
        e.drain();
        let writes = saves();
        let moved = r(200, 100, 1480, 820);
        desk(|d| d.clients.insert(GAME, moved));
        clip_poll(&mut e);
        assert_eq!(desk(|d| d.clip), moved);
        assert_eq!((e.clip_held, saved_clip(&dir)), (Some(moved), Some(moved)));
        assert_eq!(saves(), writes + 1, "one write");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wnd_proc_turns_the_clip_timer_into_a_poll() {
        win32::fake::reset();
        desk(|d| {
            d.timers.insert(TIMER_CLIP, CLIP_POLL_MS);
            d.timers.insert(99, 1);
        });
        // SAFETY: a plain call of the window procedure with a null window; it only enqueues.
        unsafe { wnd_proc(HWND::default(), WM_TIMER, WPARAM(TIMER_CLIP), LPARAM(0)) };
        assert!(EVENTS.with_borrow(|q| matches!(q.as_slice(), [Event::ClipPoll])));
        assert_eq!(clip_timer(), Some(CLIP_POLL_MS), "the poll keeps running");

        // Any other timer is still one-shot: killed, no event.
        EVENTS.with_borrow_mut(|q| q.clear());
        // SAFETY: as above.
        unsafe { wnd_proc(HWND::default(), WM_TIMER, WPARAM(99), LPARAM(0)) };
        assert!(EVENTS.with_borrow(|q| q.is_empty()));
        assert_eq!(desk(|d| d.timers.get(&99).copied()), None);
    }

    #[test]
    fn dropping_the_engine_releases_a_clip_it_holds_and_leaves_the_record_for_the_next_start() {
        let (mut e, dir) = clip_engine("clip_drop", true);
        e.sync_clip();
        assert_eq!(desk(|d| d.clip), client());
        drop(e);
        assert_eq!(desk(|d| d.clip), win32::fake::SCREEN, "cursor free");
        assert_eq!(saved_clip(&dir), Some(client()), "record stays on disk");

        // Somebody else's clip is not touched.
        let (mut e, dir2) = clip_engine("clip_drop_foreign", true);
        e.sync_clip();
        let theirs = r(10, 10, 500, 500);
        desk(|d| d.clip = theirs);
        drop(e);
        assert_eq!(desk(|d| d.clip), theirs);
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(dir2).unwrap();
    }

    #[test]
    fn the_cursor_is_not_confined_when_the_record_cannot_be_saved() {
        // No store.
        let (mut e, dir) = clip_engine("clip_nostore", true);
        e.store = None;
        e.sync_clip();
        assert_eq!(desk(|d| d.clip), win32::fake::SCREEN, "no store");
        assert_eq!(e.clip_held, None);
        assert!(desk(|d| d.clip_calls.is_empty()));
        assert!(e.take_status().is_some_and(|s| s.contains("mouse lock")));

        // A store that cannot write: its folder is a file.
        std::fs::write(dir.join("blocked"), b"").unwrap();
        e.store = Some(StateStore::open(dir.join("blocked").join("state.json")));
        e.sync_clip();
        assert_eq!(desk(|d| d.clip), win32::fake::SCREEN, "unwritable store");
        assert_eq!(e.clip_held, None);
        assert!(desk(|d| d.clip_calls.is_empty()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_clip_is_rolled_back_and_a_failed_release_is_retried() {
        let (mut e, dir) = clip_engine("clip_fail", true);
        desk(|d| d.fail_clip = true);
        e.sync_clip();
        assert_free(&e, &dir, "failed clip");
        assert!(e.take_status().is_some_and(|s| s.contains("mouse lock")));

        desk(|d| d.fail_clip = false);
        e.sync_clip();
        assert_eq!(desk(|d| d.clip), client());
        desk(|d| {
            d.fail_clip = true;
            d.foreground = OTHER;
        });
        e.sync_clip();
        assert_eq!(e.clip_held, Some(client()), "still held");
        assert_eq!(saved_clip(&dir), Some(client()), "still recorded");
        desk(|d| d.fail_clip = false);
        e.sync_clip();
        assert_free(&e, &dir, "retried release");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lock_mouse_after_placement_follows_the_plan_and_never_unlocks() {
        let (mut e, dir) = clip_engine("clip_plan", false);
        e.lock_mouse(GAME, false);
        assert_free(&e, &dir, "plan without clip_cursor");
        e.lock_mouse(GAME, true);
        assert_eq!(desk(|d| d.clip), client());
        assert!(e.managed[&GAME].clip_cursor);
        e.lock_mouse(GAME, false);
        assert_eq!(
            desk(|d| d.clip),
            client(),
            "a later apply without it keeps the lock"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An engine whose managed `h` has a place reply pending and whose guard, aimed at `target`,
    /// has just given up (three frame-only deviations in a row); the test feeds the give-up.
    fn waiting_engine(h: HWND, target: Rect) -> (Engine, isize, oneshot::Receiver<Response>) {
        let raw = win32::hwnd_to_isize(h);
        let (tx, rx) = oneshot::channel();
        let mut m = managed_now(h, 0);
        m.target = target;
        let mut g = Guard::new(GuardConfig::default(), target, 0);
        let frame_only = Observation::Deviated {
            rect: target,
            frame_back: true,
        };
        g.on_observation(20, frame_only);
        g.on_reasserted(70);
        g.on_observation(77, frame_only);
        g.on_reasserted(227);
        assert_eq!(
            g.on_observation(234, frame_only),
            Action::GiveUp { forced: None }
        );
        m.guard = Some(g);
        m.pending = Some(Pending {
            reply: Some(Reply { id: Id::Num(1), tx }),
            started: 0,
            first_dev: None,
            frame_back_seen: false,
            deadline: PENDING_GRACE_MS,
            answer_at: None,
            warnings: Vec::new(),
        });
        let mut e = bare_engine();
        e.managed.insert(raw, m);
        (e, raw, rx)
    }

    fn unanswered(rx: &mut oneshot::Receiver<Response>) -> bool {
        matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty))
    }

    fn applied(resp: Response) -> ApplyResult {
        serde_json::from_value(resp.result.expect("an ok reply")).unwrap()
    }

    /// A give-up with a reply pending answers one settle window later, from the tick, with the
    /// window as it is then; a settle and a give-up without a reply are unchanged.
    fn guard_give_up_answers_one_settle_window_later(h: HWND) {
        let here = win32::window_rect(h).unwrap();
        let (mut e, raw, mut rx) = waiting_engine(h, here);
        e.handle_action(raw, Action::GiveUp { forced: None }, 1000);
        assert!(unanswered(&mut rx), "answered at the give-up instant");
        assert!(e.managed[&raw].pending.is_some());
        e.tick_at(1599);
        assert!(unanswered(&mut rx), "answered inside the settle window");
        e.tick_at(1600);
        let res = applied(rx.try_recv().expect("answered one settle window later"));
        assert!(!res.settled);
        assert_eq!(res.r#final, here);
        let got: Vec<_> = (res.warnings.iter())
            .filter(|w| w.code != "style_reverted")
            .map(|w| (&w.code[..], &w.data))
            .collect();
        assert_eq!(got, [("fights_back", &json!({ "style": true }))]);
        assert!(e.managed[&raw].pending.is_none());

        // Settled answers at once, as before.
        let (mut e, raw, mut rx) = waiting_engine(h, here);
        if let Some(m) = e.managed.get_mut(&raw) {
            m.guard = Some(Guard::new(GuardConfig::default(), here, 0));
        }
        e.handle_action(raw, Action::Settled, 1000);
        assert!(applied(rx.try_recv().expect("answered")).settled);

        // No reply to wait for: nothing is kept pending.
        let (mut e, raw, _rx) = waiting_engine(h, here);
        if let Some(p) = e.managed.get_mut(&raw).and_then(|m| m.pending.as_mut()) {
            p.reply = None;
        }
        e.handle_action(raw, Action::GiveUp { forced: None }, 1000);
        assert!(e.managed[&raw].pending.is_none());
    }

    /// The window changes during the wait: `final`, `size_forced` and `fights_back.forced` all
    /// report the window as it is when the answer is sent, not as it was at the give-up.
    fn a_size_forced_during_the_wait_is_what_the_reply_reports(h: HWND) {
        let here = win32::window_rect(h).unwrap();
        let forced = r(10, 20, 310, 220);
        let (mut e, raw, mut rx) = waiting_engine(h, here);
        e.handle_action(raw, Action::GiveUp { forced: None }, 1000);
        win32::set_pos(h, forced, win32::SWP_APPLY).unwrap();
        e.tick_at(1600);
        win32::set_pos(h, here, win32::SWP_APPLY).unwrap();
        let res = applied(rx.try_recv().expect("answered"));
        assert_eq!(res.r#final, forced);
        let got: Vec<_> = (res.warnings.iter())
            .filter(|w| w.code != "style_reverted")
            .map(|w| (&w.code[..], &w.data))
            .collect();
        assert_eq!(
            got,
            [
                (
                    "size_forced",
                    &json!({ "w": 300, "h": 200, "after_ms": null })
                ),
                ("fights_back", &json!({ "forced": { "w": 300, "h": 200 } })),
            ]
        );
    }

    /// The guard's `forced` may be a stale intermediate rect: off the target at answer time
    /// `fights_back.forced` is the final size (as `size_forced`); at the target it is the guard's.
    fn forced_is_the_final_size_off_target_and_the_guards_at_target(h: HWND) {
        let here = win32::window_rect(h).unwrap();
        let stale = r(0, 0, 480, 270);
        let forced_of = |target: Rect| {
            let (mut e, raw, mut rx) = waiting_engine(h, target);
            e.handle_action(
                raw,
                Action::GiveUp {
                    forced: Some(stale),
                },
                1000,
            );
            e.tick_at(1600);
            let res = applied(rx.try_recv().expect("answered"));
            (res.warnings.into_iter())
                .find(|w| w.code == "fights_back")
                .expect("fights_back")
                .data
        };
        let (w, hh) = (here.width(), here.height());
        assert_eq!(
            forced_of(r(0, 0, 100, 100)),
            json!({ "forced": { "w": w, "h": hh } })
        );
        assert_eq!(forced_of(here), json!({ "forced": { "w": 480, "h": 270 } }));
    }

    /// Restore, quit, a closed window and the reply deadline all answer a reply that waits past
    /// a give-up, so no client hangs.
    fn every_exit_during_the_wait_answers_the_reply(h: HWND) {
        let here = win32::window_rect(h).unwrap();
        let error_of =
            |rx: &mut oneshot::Receiver<Response>| rx.try_recv().expect("answered").error;

        let (mut e, raw, mut rx) = waiting_engine(h, here);
        e.handle_action(raw, Action::GiveUp { forced: None }, 1000);
        e.restore_window(raw);
        assert_eq!(error_of(&mut rx).map(|b| b.code), Some(ErrorCode::Busy));

        let (mut e, raw, mut rx) = waiting_engine(h, here);
        e.handle_action(raw, Action::GiveUp { forced: None }, 1000);
        e.shutdown();
        assert_eq!(error_of(&mut rx).map(|b| b.code), Some(ErrorCode::Busy));

        // The hwnd now belongs to another process: the same as a closed window.
        let (mut e, raw, mut rx) = waiting_engine(h, here);
        e.handle_action(raw, Action::GiveUp { forced: None }, 1000);
        if let Some(m) = e.managed.get_mut(&raw) {
            m.pid += 1;
        }
        e.tick_at(1100);
        assert_eq!(
            error_of(&mut rx).map(|b| b.code),
            Some(ErrorCode::WindowGone)
        );

        // A give-up so late that the settle window would end past the reply deadline.
        let (mut e, raw, mut rx) = waiting_engine(h, here);
        e.handle_action(raw, Action::GiveUp { forced: None }, PENDING_GRACE_MS - 100);
        e.tick_at(PENDING_GRACE_MS - 1);
        assert!(unanswered(&mut rx));
        e.tick_at(PENDING_GRACE_MS);
        assert!(!applied(rx.try_recv().expect("answered at the deadline")).settled);
    }

    /// A game that restores its frame first and forces its size only by re-assert time: the
    /// rect `perform_reassert` finds reaches the guard, so the fight ends as a forced size.
    fn reassert_time_deviation_reaches_the_guard(h: HWND) {
        let here = win32::window_rect(h).unwrap();
        let target = r(5, 5, 645, 485);
        let (mut e, raw, _rx) = waiting_engine(h, target);
        if let Some(m) = e.managed.get_mut(&raw) {
            m.guard = Some(Guard::new(GuardConfig::default(), target, 0));
        }
        let dev = |frame_back| Observation::Deviated {
            rect: target,
            frame_back,
        };
        // The first deviation the guard saw is style-only: the window was at the target.
        let g = e.managed.get_mut(&raw).and_then(|m| m.guard.as_mut());
        assert_eq!(
            g.unwrap().on_observation(20, dev(true)),
            Action::ReassertAt(70)
        );
        // By re-assert time the window is not at the target: that rect is what the guard needs.
        e.perform_reassert(raw, 70);
        win32::set_pos(h, here, win32::SWP_APPLY).unwrap();
        let mut g =
            (e.managed.remove(&raw).and_then(|m| m.guard)).expect("the re-assert kept the guard");
        assert_eq!(g.on_observation(77, dev(true)), Action::ReassertAt(227));
        g.on_reasserted(227);
        assert_eq!(
            g.on_observation(234, dev(true)),
            Action::GiveUp { forced: Some(here) }
        );
    }
}
